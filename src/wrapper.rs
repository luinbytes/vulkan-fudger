//! Wrapper mode. The process Steam's fossilize_replay execs (`handoff`) does no I/O of its
//! own: it runs the planner as a memory-limited child under a deadline, reads its one-line
//! decision, and execs the original fossilize_replay whatever happens. All cache access,
//! logging and the driver probe happen in the child (`planner`).

use crate::foz::{self, Key, TAG_APPINFO};
use crate::plan::{self, Issued};
use crate::{ORIGINAL_ENV, WRAPPER_ENV, argv, cache_dir, open_regular, publish, random_hex, read_regular, write_atomic};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// Internal subcommand that runs the planner.
pub const PLAN_CMD: &str = "__vulkan-fudger-plan";
/// From launching the planner to its decision.
const PLAN_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// Part of the planner's time the dependency closure may use (a cold tier-2 closure on the
/// 5.68 GB BeamNG archive is the slowest case).
const DEPS_BUDGET: Duration = Duration::from_secs(40);
/// Address-space limit of the planner. Planning the 5.68 GB BeamNG archive peaks at about
/// 0.3 GB resident; the rest is headroom for larger crowd databases.
const PLAN_AS_LIMIT: u64 = 2 << 30;
const MAX_DECISION: usize = 4096;
/// Graphics, compute and raytracing pipelines.
const MASK_PIPELINES: &str = "2c0";
/// Application info and the pipelines.
const MASK_APPINFO_AND_PIPELINES: &str = "2c1";
/// The only masks a decision may carry.
const MASKS: [&str; 2] = [MASK_PIPELINES, MASK_APPINFO_AND_PIPELINES];
const STATE_MAGIC: &str = "vulkan-fudger state 3";
/// Age after which our own whitelists, probe directories and temporary files are deleted.
/// Far longer than a whitelist path can sit between being handed over and being opened.
const PRUNE_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

unsafe extern "C" {
    static environ: *const *const libc::c_char;
}

/// Plans in a child process, then execs `original` with the planned arguments, falling back
/// to `argv` exactly as we received it (`args` is the same vector as a slice). Only returns
/// control to the OS by exec or exit(127).
pub fn handoff(original: &CStr, argv: *const *const libc::c_char, args: &[*const libc::c_char]) -> ! {
    // A panic message must not block on a stalled stderr.
    std::panic::set_hook(Box::new(|_| {}));
    if std::env::var_os("VULKAN_FUDGER_DISABLE").is_none_or(|v| v != "1")
        && !children_auto_reaped()
        && let Ok(Some(planned)) = std::panic::catch_unwind(|| plan_in_child(original, args))
    {
        let mut ptrs: Vec<*const libc::c_char> = planned.iter().map(|a| a.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        exec(original, ptrs.as_ptr());
    }
    exec(original, argv);
    eprintln!("vulkan-fudger: cannot exec original fossilize_replay {}: {}", original.to_string_lossy(), io::Error::last_os_error());
    std::process::exit(127);
}

/// With SIGCHLD ignored (or SA_NOCLDWAIT) the kernel reaps children itself, so waiting for
/// the planner is unreliable and its PID could be reused before we signal it.
fn children_auto_reaped() -> bool {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut sa) != 0
            || sa.sa_sigaction == libc::SIG_IGN
            || sa.sa_flags & libc::SA_NOCLDWAIT != 0
    }
}

/// Replaces this process with `path` and the null-terminated `argv`, keeping the signal mask
/// and dispositions, every inherited fd and the environment, except
/// `FOSSILIZE_REPLAY_WRAPPER` (which would loop back to us). Returns only if exec fails.
fn exec(path: &CStr, argv: *const *const libc::c_char) {
    let prefix = format!("{WRAPPER_ENV}=");
    let mut envp = vec![];
    unsafe {
        let mut p = environ;
        while !p.is_null() && !(*p).is_null() {
            if !CStr::from_ptr(*p).to_bytes().starts_with(prefix.as_bytes()) {
                envp.push(*p);
            }
            p = p.add(1);
        }
        envp.push(std::ptr::null());
        libc::execve(path.as_ptr(), argv, envp.as_ptr());
    }
}

/// The planned argument vector (argv[0] included), or `None` to run the original one.
fn plan_in_child(original: &CStr, args: &[*const libc::c_char]) -> Option<Vec<CString>> {
    let deadline = Instant::now() + PLAN_TIMEOUT;
    let (argv0, rest) = args.split_first()?;
    let arg = |&p: &*const libc::c_char| unsafe { CStr::from_ptr(p) };
    let parent = std::process::id() as libc::pid_t;
    let mut cmd = Command::new("/proc/self/exe");
    cmd.arg(PLAN_CMD)
        .arg(address_space_limit().to_string())
        .arg(OsStr::from_bytes(original.to_bytes()))
        .args(rest.iter().map(|a| OsStr::from_bytes(arg(a).to_bytes())))
        .env_remove(WRAPPER_ENV)
        .env_remove(ORIGINAL_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let limit = PLAN_AS_LIMIT.min(address_space_limit());
    unsafe { cmd.pre_exec(move || child_setup(parent, limit)) };
    let mut child = cmd.spawn().ok()?;
    let out = read_decision(&mut child, deadline);
    stop(&mut child);
    let (mask, whitelist) = parse_decision(&out?)?;
    let rest = rest.iter().map(|a| arg(a).to_str().ok().map(String::from)).collect::<Option<Vec<_>>>()?;
    let planned = planned_args(&rest, &mask, &whitelist)?;
    std::iter::once(Some(arg(argv0).to_owned())).chain(planned.into_iter().map(|a| CString::new(a).ok())).collect()
}

/// Kills `child` only while it is still our un-reaped child (so its PID cannot have been
/// reused), then gives it a moment to be reaped. One stuck in the kernel (stalled
/// filesystem) may not die at once; it is not waited for.
fn stop(child: &mut Child) {
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
        let reap_by = Instant::now() + Duration::from_secs(2);
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < reap_by {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The soft address-space limit we were started with (`u64::MAX` when unlimited).
fn address_space_limit() -> u64 {
    let mut lim = libc::rlimit { rlim_cur: libc::RLIM_INFINITY, rlim_max: libc::RLIM_INFINITY };
    unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut lim) };
    lim.rlim_cur as u64
}

/// The replay arguments for a decision: `args` restricted to the single crowd database,
/// plus the whitelist. The parent execs exactly this; the planner checks it can before it
/// records anything.
fn planned_args(args: &[String], mask: &str, whitelist: &str) -> Option<Vec<String>> {
    let mut planned = argv::single_database(args).ok()?;
    planned.extend(["--on-disk-replay-whitelist".into(), whitelist.into(), "--on-disk-replay-whitelist-mask".into(), mask.into()]);
    Some(planned)
}

/// Everything the child wrote, once it has exited successfully before `deadline`.
fn read_decision(child: &mut Child, deadline: Instant) -> Option<Vec<u8>> {
    let mut out = child.stdout.take()?;
    let mut buf = vec![];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        let mut p = libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let ms = left.as_millis().min(i32::MAX as u128 - 1) as i32 + 1;
        if unsafe { libc::poll(&mut p, 1, ms) } <= 0 {
            continue; // timeout or EINTR: re-check the deadline
        }
        let mut chunk = [0u8; 512];
        match out.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) if buf.len() + n <= MAX_DECISION => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.success().then_some(buf),
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => return None,
        }
    }
    None
}

/// The mask for a whitelist that lists `apps` (application infos) besides pipelines.
pub fn whitelist_mask(apps: &[u64]) -> &'static str {
    if apps.is_empty() { MASK_PIPELINES } else { MASK_APPINFO_AND_PIPELINES }
}

fn encode_decision(mask: &str, whitelist: &str) -> String {
    format!("W {mask} {whitelist}\n")
}

/// `W <mask> <absolute whitelist path>\n` -> (mask, path), for a mask in `MASKS` only.
fn parse_decision(out: &[u8]) -> Option<(String, String)> {
    let line = std::str::from_utf8(out).ok()?.strip_prefix("W ")?.strip_suffix('\n')?;
    let (mask, path) = line.split_once(' ')?;
    (MASKS.contains(&mask) && path.starts_with('/') && !path.contains(['\n', '\0'])).then(|| (mask.into(), path.into()))
}

/// Runs in a forked child before exec (async-signal-safe calls only): die with the parent,
/// let none of our fds above stderr (Steam's --shmem-fd/--control-fd) survive the exec, and
/// set the soft address-space limit to `as_limit` (capped by the hard limit). Fails, so the
/// child never starts, if the fds cannot all be marked close-on-exec.
fn child_setup(parent: libc::pid_t, as_limit: u64) -> io::Result<()> {
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 || libc::getppid() != parent {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if libc::getrlimit(libc::RLIMIT_AS, &mut lim) != 0 {
            return Err(io::Error::last_os_error());
        }
        lim.rlim_cur = (as_limit as libc::rlim_t).min(lim.rlim_max);
        if libc::setrlimit(libc::RLIMIT_AS, &lim) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

enum Decision {
    /// Mask, whitelist path, log line.
    Whitelist(&'static str, String, String),
    PassThrough(String),
}

/// The planner child: `args` = the wrapper's soft address-space limit, the original binary,
/// then the replay arguments. Writes the decision for `handoff` to stdout and logs it.
pub fn planner(args: &[OsString]) -> i32 {
    let decision = match args {
        [limit, original, rest @ ..] => match limit.to_str().and_then(|l| l.parse().ok()) {
            Some(limit) => decide(original, limit, rest),
            None => Err("bad address-space limit".into()),
        },
        _ => Err("no original binary".into()),
    };
    let (out, line, keep) = match decision {
        Ok(Decision::Whitelist(mask, path, line)) => (encode_decision(mask, &path), format!("whitelist {line}"), Some(path)),
        Ok(Decision::PassThrough(why)) => ("P\n".into(), format!("passthrough {why}"), None),
        Err(e) => ("P\n".into(), format!("fail-open {e}"), None),
    };
    log_line(&line);
    if let Ok(dir) = cache_dir() {
        prune(&dir, keep.as_deref().map(Path::new), SystemTime::now());
    }
    let mut stdout = io::stdout().lock();
    if stdout.write_all(out.as_bytes()).and_then(|_| stdout.flush()).is_err() {
        return 1;
    }
    0
}

/// Appends to the cache log; skipped unless the log is a regular file (never a FIFO or symlink).
fn log_line(line: &str) {
    let Ok(dir) = cache_dir() else { return };
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(mut f) = open_regular(&dir.join("log"), OpenOptions::new().append(true).create(true)) {
        let _ = f.write_all(format!("{now} pid={} {line}\n", std::os::unix::process::parent_id()).as_bytes());
    }
}

fn hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn hex_name(name: &str, prefix: &str, suffix: &str) -> bool {
    name.strip_prefix(prefix).and_then(|s| s.strip_suffix(suffix)).is_some_and(hex16)
}

fn prunable_file(name: &str) -> bool {
    if hex_name(name, "whitelist-", ".foz") {
        return true;
    }
    // create_temp appends this suffix to the exact cache file it is publishing.
    let Some((base, nonce)) = name.rsplit_once(".tmp.") else { return false };
    hex16(nonce)
        && (hex_name(base, "whitelist-", ".foz")
            || hex_name(base, "state-", "")
            || hex_name(base, "db-", ".bin")
            || hex_name(base, "deps-", "-1.bin")
            || hex_name(base, "deps-", "-2.bin"))
}

/// Deletes our own whitelists, temporary files and probe directories in `cache` last
/// modified more than `PRUNE_AGE` before `now`, except `keep`. Symlinks and anything else
/// are left alone.
fn prune(cache: &Path, keep: Option<&Path>, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(cache) else { return };
    for e in entries.flatten() {
        let (path, name) = (e.path(), e.file_name());
        let Some(name) = name.to_str() else { continue };
        // DirEntry::metadata does not follow symlinks.
        let Ok(m) = e.metadata() else { continue };
        let old = m.modified().is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > PRUNE_AGE));
        if !old || keep == Some(path.as_path()) {
            continue;
        }
        if m.is_file() && prunable_file(name) {
            let _ = std::fs::remove_file(&path);
        } else if m.is_dir() && hex_name(name, "probe-", "") {
            for f in PROBE_FILES {
                if std::fs::symlink_metadata(path.join(f)).is_ok_and(|m| m.is_file()) {
                    let _ = std::fs::remove_file(path.join(f));
                }
            }
            let _ = std::fs::remove_dir(&path);
        }
    }
}

fn decide(original: &OsStr, as_limit: u64, args: &[OsString]) -> Result<Decision, String> {
    let start = Instant::now();
    let pass = |why: &str| Ok(Decision::PassThrough(why.into()));
    let Some(args) = args.iter().map(|a| a.to_str().map(String::from)).collect::<Option<Vec<_>>>() else {
        return pass("non-UTF-8 argument");
    };
    let r = match argv::classify(&args) {
        Ok(r) => r,
        Err(why) => return pass(&why),
    };
    if let Err(why) = argv::single_database(&args) {
        return pass(&why);
    }
    let crowd_index = (0..r.databases.len()).find(|i| !r.implicit.contains(i)).unwrap();
    let crowd_path = Path::new(&r.databases[crowd_index]);
    // fossilize_replay picks the reader for a single database by its extension.
    if !r.databases[crowd_index].ends_with(".foz") {
        return pass("database to whitelist is not a .foz archive");
    }
    let max = match std::env::var("VULKAN_FUDGER_MAX_TIER") {
        Err(_) => 3,
        Ok(v) => v.parse().ok().filter(|m| (1..=3).contains(m)).ok_or(format!("bad VULKAN_FUDGER_MAX_TIER={v}"))?,
    };
    let cache = cache_dir()?;
    let base = canonical_base(&r.replayer_cache).map_err(|e| format!("replayer cache {}: {e}", r.replayer_cache))?;
    let uuid = probe_uuid(original, r.device_index.as_deref(), &cache, as_limit)?;

    let dbs = r
        .databases
        .iter()
        .map(|db| plan::open_db(Path::new(db), &cache).map_err(|e| format!("{db}: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    let locals: Vec<_> = r.implicit.iter().map(|&i| &dbs[i].summary).collect();
    let crowd_db = &dbs[crowd_index];
    let crowd = &crowd_db.summary;
    let tiers = plan::compute_tiers(&locals, &[crowd]);
    if !tiers.has_links {
        return pass("no application links in databases");
    }
    let my_apps = match plan::whitelist_apps(&tiers, &[crowd]) {
        Ok(apps) => apps,
        Err(why) => return pass(&why),
    };
    let mask = whitelist_mask(&my_apps);
    // Progress is read under the lock, so concurrent planners decide in the order they record.
    let state = State::lock(&cache, &base, &uuid, crowd_db.id)?;
    let (done, in_base) = plan::replayed(&base, &uuid).map_err(|e| format!("replayer cache: {e}"))?;
    let (p1, p2) = plan::pending(&tiers, crowd, &done);
    let prev = match state.read() {
        Ok(prev) => prev,
        Err(()) => {
            state.remove()?;
            return pass(&format!(
                "invalid state for {base} {uuid}: stock replay for this invocation, the next one starts again at tier 1"
            ));
        }
    };
    let issued = plan::choose_tier(p1, p2, in_base, prev, max);
    let mut line = format!(
        "tier={} strikes={} issued={} t0={} t1={} t2={} pending1={p1} pending2={p2} replayed={} total={} apps={} uuid={uuid} cache={base}",
        issued.tier,
        issued.strikes,
        issued.count,
        tiers.t0.len(),
        tiers.t1.len(),
        tiers.t2.len(),
        done.len(),
        tiers.total,
        my_apps.len(),
    );
    if issued.tier >= 3 {
        state.write(issued)?;
        return Ok(Decision::PassThrough(format!("{line} plan_ms={}", start.elapsed().as_millis())));
    }
    let selected: Vec<Key> = tiers.upto(issued.tier).collect();
    // A whitelist of application info alone replays nothing and reports success.
    if !plan::any_replayable(&selected, &[crowd]) {
        return pass(&format!("no tier-{} pipeline is in the crowd database; {line}", issued.tier));
    }
    let deps = plan::dependencies(crowd_db, &selected, issued.tier, &cache, start + DEPS_BUDGET)
        .map_err(|e| format!("pipeline dependencies: {e}"))?;
    line += &format!(" parents={} parents_unknown={}", deps.added.len(), deps.unknown);
    let data = foz::whitelist_bytes(my_apps.iter().map(|&a| (TAG_APPINFO, a)).chain(selected).chain(deps.added));
    // Content-addressed and never replaced, so a running replay never sees its whitelist change.
    let wl = cache.join(format!("whitelist-{:016x}.foz", plan::fnv(&data)));
    publish(&wl, &data).map_err(|e| format!("{}: {e}", wl.display()))?;
    // Its age, for pruning, counts from the last time it was issued.
    let _ = File::open(&wl).and_then(|f| f.set_modified(SystemTime::now()));
    let wl = wl.into_os_string().into_string().map_err(|_| "non-UTF-8 cache path")?;
    // Record nothing the parent would not exec.
    if parse_decision(encode_decision(mask, &wl).as_bytes()).and_then(|(m, p)| planned_args(&args, &m, &p)).is_none() {
        return Err(format!("unusable whitelist path {wl}"));
    }
    if !crowd_db.is_at(crowd_path) {
        return Err(format!("{} was replaced while planning", crowd_path.display()));
    }
    state.write(issued)?;
    Ok(Decision::Whitelist(mask, wl, format!("{line} plan_ms={}", start.elapsed().as_millis())))
}

/// Absolute replayer-cache base with its directory canonicalised.
fn canonical_base(base: &str) -> Result<String, String> {
    let p = Path::new(base);
    let name = p.file_name().ok_or("no file name")?;
    let dir = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let dir = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    dir.join(name).into_os_string().into_string().map_err(|_| "non-UTF-8 path".into())
}

/// Escalation state for one replayer cache and driver UUID, held under the cache lock. It
/// is only valid for one crowd database: a different one starts again at tier 1.
struct State {
    _lock: File,
    path: PathBuf,
    /// Magic, UUID and hex-encoded cache base: what the record must start with.
    head: String,
    db: String,
}

impl State {
    fn lock(cache: &Path, base: &str, uuid: &str, db: [u64; 4]) -> Result<State, String> {
        let lock_path = cache.join("lock");
        let lock = open_regular(&lock_path, OpenOptions::new().write(true).create(true))
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!("lock: {}", io::Error::last_os_error()));
        }
        let hex: String = base.bytes().map(|b| format!("{b:02x}")).collect();
        Ok(State {
            _lock: lock,
            path: cache.join(format!("state-{:016x}", plan::fnv(format!("{base}\0{uuid}").as_bytes()))),
            head: format!("{STATE_MAGIC}\n{uuid}\n{hex}\n"),
            db: format!("{} {} {} {}", db[0], db[1], db[2], db[3]),
        })
    }

    /// `Ok(None)` when there is no state yet or it belongs to another crowd database;
    /// `Err` when it exists but is unusable.
    fn read(&self) -> Result<Option<Issued>, ()> {
        let data = match read_regular(&self.path, 16 << 10) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            r => r.map_err(drop)?,
        };
        let text = String::from_utf8(data).map_err(drop)?;
        let lines: Vec<&str> = text.strip_prefix(&self.head).ok_or(())?.split_terminator('\n').collect();
        let [db, nums] = lines[..] else { return Err(()) };
        let f: Vec<&str> = nums.split(' ').collect();
        // Records written before the replayed count was kept have four numbers.
        let (t, p, s, c, r) = match f[..] {
            [t, p, s, c] => (t, p, s, c, "0"),
            [t, p, s, c, r] => (t, p, s, c, r),
            _ => return Err(()),
        };
        let issued = Issued {
            tier: t.parse().map_err(drop)?,
            pending: p.parse().map_err(drop)?,
            strikes: s.parse().map_err(drop)?,
            count: c.parse().map_err(drop)?,
            replayed: r.parse().map_err(drop)?,
        };
        if !(1..=3).contains(&issued.tier) {
            return Err(());
        }
        Ok((db == self.db).then_some(issued))
    }

    fn write(&self, i: Issued) -> Result<(), String> {
        write_atomic(&self.path, |f| {
            write!(f, "{}{}\n{} {} {} {} {}\n", self.head, self.db, i.tier, i.pending, i.strikes, i.count, i.replayed)
        })
            .map_err(|e| format!("{}: {e}", self.path.display()))
    }

    fn remove(&self) -> Result<(), String> {
        std::fs::remove_file(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

const PROBE_FILES: [&str; 2] = ["empty.foz", "pipeline_cache.bin"];

/// The driver's pipelineCacheUUID as Fossilize spells it in replayer cache file names.
/// Runs the original binary on an empty archive, with the address-space limit we were
/// started with, and reads the header of the pipeline cache it saves (the replayer cache
/// file itself is only created once a pipeline replays).
fn probe_uuid(original: &OsStr, device_index: Option<&str>, cache: &Path, as_limit: u64) -> Result<String, String> {
    let dir = cache.join(format!("probe-{}", random_hex().map_err(|e| e.to_string())?));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let (db, pc) = (dir.join(PROBE_FILES[0]), dir.join(PROBE_FILES[1]));
    let result = (|| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&db)
            .and_then(|mut f| f.write_all(&foz::empty_archive()))
            .map_err(|e| e.to_string())?;
        let mut cmd = Command::new(original);
        cmd.arg(&db).arg("--on-disk-pipeline-cache").arg(&pc);
        if let Some(d) = device_index {
            cmd.args(["--device-index", d]);
        }
        cmd.env_remove(WRAPPER_ENV)
            .env_remove(ORIGINAL_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let parent = std::process::id() as libc::pid_t;
        unsafe { cmd.pre_exec(move || child_setup(parent, as_limit)) };
        let mut child = cmd.spawn().map_err(|e| format!("probe spawn: {e}"))?;
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let status = loop {
            if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
                break s;
            }
            if Instant::now() > deadline {
                stop(&mut child);
                return Err("probe timed out".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if !status.success() {
            return Err(format!("probe {status}"));
        }
        // Valid driver data may follow the header; only the header is read.
        let mut head = [0u8; 32];
        open_regular(&pc, OpenOptions::new().read(true))
            .and_then(|mut f| f.read_exact(&mut head))
            .map_err(|e| format!("probe pipeline cache: {e}"))?;
        uuid_from_pipeline_cache(&head)
    })();
    // Only what this invocation created.
    let _ = std::fs::remove_file(&db);
    let _ = std::fs::remove_file(&pc);
    let _ = std::fs::remove_dir(&dir);
    result
}

fn uuid_from_pipeline_cache(data: &[u8; 32]) -> Result<String, String> {
    // VkPipelineCacheHeaderVersionOne: u32 size (32), u32 version (1), u32 vendor, u32 device, u8 uuid[16].
    let word = |i: usize| u32::from_le_bytes(data[i..i + 4].try_into().unwrap());
    if word(0) != 32 || word(4) != 1 {
        return Err("unexpected pipeline cache header".into());
    }
    // Fossilize writes the low nibble of each byte first.
    const HEX: &[u8; 16] = b"0123456789abcdef";
    Ok(data[16..32].iter().flat_map(|b| [HEX[(b & 15) as usize] as char, HEX[(b >> 4) as usize] as char]).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_nibble_order_matches_fossilize() {
        // Header saved by NVIDIA 615.78 on an RTX 3060; Steam names the cache replay_cache.06985ededc91087ff6c975eefa1448b9.foz.
        let mut pc = [0u8; 32];
        pc[..16].copy_from_slice(&[0x20, 0, 0, 0, 1, 0, 0, 0, 0xde, 0x10, 0, 0, 0x04, 0x25, 0, 0]);
        pc[16..].copy_from_slice(&[0x60, 0x89, 0xe5, 0xed, 0xcd, 0x19, 0x80, 0xf7, 0x6f, 0x9c, 0x57, 0xee, 0xaf, 0x41, 0x84, 0x9b]);
        assert_eq!(uuid_from_pipeline_cache(&pc).unwrap(), "06985ededc91087ff6c975eefa1448b9");
        // Only a version-one header that says it is 32 bytes.
        for (i, v) in [(0, 0x21), (0, 0x10), (4, 2)] {
            let mut bad = pc;
            bad[i] = v;
            assert!(uuid_from_pipeline_cache(&bad).is_err());
        }
    }

    #[test]
    fn decision_line() {
        assert_eq!(parse_decision(b"W 2c1 /c/wl.foz\n"), Some(("2c1".into(), "/c/wl.foz".into())));
        assert_eq!(parse_decision(b"W 2c0 /c/a b.foz\n"), Some(("2c0".into(), "/c/a b.foz".into())));
        for bad in [
            &b"P\n"[..], b"W 2c1 /c/wl.foz", b"W 2c1 rel.foz\n", b"W zz /c/wl.foz\n", b"W 2c1 /c/w\nl\n", b"",
            b"W pipeline /c/wl.foz\n", b"W fff /c/wl.foz\n", b"W 2C1 /c/wl.foz\n",
        ] {
            assert_eq!(parse_decision(bad), None, "{}", String::from_utf8_lossy(bad));
        }
        // Every mask the planner can emit is one the parent accepts.
        for mask in MASKS {
            assert!(parse_decision(encode_decision(mask, "/c/wl.foz").as_bytes()).is_some());
        }
    }

    #[test]
    fn crowd_only_final_argv() {
        // No local capture: pipelines-only mask, and the parent execs the whitelist.
        let args: Vec<String> = "crowd.foz --master-process --num-threads 4 --replayer-cache /d/rc --device-index 0"
            .split(' ')
            .map(String::from)
            .collect();
        let (m, p) = parse_decision(encode_decision(MASK_PIPELINES, "/c/wl.foz").as_bytes()).unwrap();
        assert_eq!(
            planned_args(&args, &m, &p).unwrap().join(" "),
            "crowd.foz --master-process --num-threads 4 --replayer-cache /d/rc --device-index 0 \
             --on-disk-replay-whitelist /c/wl.foz --on-disk-replay-whitelist-mask 2c0"
        );
    }

    #[test]
    fn decision_pipe_is_bounded() {
        let run = |script: &str, timeout_ms: u64| {
            let mut child = Command::new("sh").args(["-c", script]).stdout(Stdio::piped()).spawn().unwrap();
            let out = read_decision(&mut child, Instant::now() + Duration::from_millis(timeout_ms));
            let _ = child.kill();
            let _ = child.wait();
            out.and_then(|o| parse_decision(&o))
        };
        assert_eq!(run("printf 'W 2c1 /c/wl.foz\\n'", 5000), Some(("2c1".into(), "/c/wl.foz".into())));
        assert_eq!(run("printf 'W 2c1 /c/wl.foz\\n'; exit 3", 5000), None, "failed child");
        assert_eq!(run("head -c 100000 /dev/zero", 5000), None, "oversized");
        assert_eq!(run("printf 'garbage\\n'", 5000), None, "garbage");
        let start = Instant::now();
        assert_eq!(run("printf 'W 2c1 /c/wl.foz\\n'; exec sleep 10", 300), None, "timeout");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("vf-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One planner invocation's state step, as `decide` does it.
    fn step(cache: &Path, base: &str, uuid: &str, db: u64) -> Option<u8> {
        step_with(cache, base, uuid, db, (10, 5), 0)
    }

    fn step_with(cache: &Path, base: &str, uuid: &str, db: u64, (p1, p2): (u64, u64), replayed: u64) -> Option<u8> {
        let state = State::lock(cache, base, uuid, [db, 0, 0, 0]).unwrap();
        match state.read() {
            Ok(prev) => {
                let issued = plan::choose_tier(p1, p2, replayed, prev, 3);
                state.write(issued).unwrap();
                Some(issued.tier)
            }
            Err(()) => {
                state.remove().unwrap();
                None
            }
        }
    }

    #[test]
    fn shard_rotation_is_not_a_clear() {
        let dir = temp_dir("shards");
        let cache = dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let base = dir.join("replay_cache").to_str().unwrap().to_string();
        foz::write_whitelist(Path::new(&format!("{base}.aaaa.foz")), [(6, 1)]).unwrap();
        let shard = format!("{base}.aaaa.1.foz");
        // A numbered shard with 100 unrelated pipelines appears and goes while the base
        // archive keeps its one: stock replay is reached once and stays.
        let seen: Vec<u8> = (0..24)
            .map(|n| {
                if n % 2 == 0 {
                    foz::write_whitelist(Path::new(&shard), (100..200).map(|h| (6, h))).unwrap();
                } else {
                    std::fs::remove_file(&shard).unwrap();
                }
                let (_, in_base) = plan::replayed(&base, "aaaa").unwrap();
                step_with(&cache, &base, "aaaa", 1, (10, 5), in_base).unwrap()
            })
            .collect();
        assert_eq!(seen[..6], [1, 1, 1, 2, 2, 2]);
        assert!(seen[6..].iter().all(|&t| t == 3), "{seen:?}");
        // Clearing the base archive is a clear: tier 1 again.
        std::fs::remove_file(format!("{base}.aaaa.foz")).unwrap();
        let (_, in_base) = plan::replayed(&base, "aaaa").unwrap();
        assert_eq!(step_with(&cache, &base, "aaaa", 1, (10, 5), in_base), Some(1));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn state_is_per_cache_uuid_and_database() {
        let cache = temp_dir("state");
        // Two drivers alternating on one replayer cache, neither making progress: each
        // escalates after three strikes on its own record.
        let mut seen = vec![];
        for _ in 0..4 {
            for uuid in ["aaaa", "bbbb"] {
                seen.push(step(&cache, "/rc/replay_cache", uuid, 1).unwrap());
            }
        }
        assert_eq!(seen, [1, 1, 1, 1, 1, 1, 2, 2]);
        // Another replayer cache with the same UUID starts fresh, even one whose name holds a newline.
        assert_eq!(step(&cache, "/rc2/replay_cache", "aaaa", 1), Some(1));
        assert_eq!(step(&cache, "/rc/replay\n_cache", "aaaa", 1), Some(1));
        assert_eq!(step(&cache, "/rc/replay\n_cache", "aaaa", 1), Some(1));
        let state = State::lock(&cache, "/rc/replay\n_cache", "aaaa", [1, 0, 0, 0]).unwrap();
        assert_eq!(state.read().unwrap().unwrap().count, 2);
        drop(state);
        // A new crowd database starts again at tier 1.
        assert_eq!(step(&cache, "/rc/replay_cache", "aaaa", 1), Some(2));
        assert_eq!(step(&cache, "/rc/replay_cache", "aaaa", 2), Some(1));

        // Invalid state: stock replay once, then fresh at tier 1.
        let path = cache.join(format!("state-{:016x}", plan::fnv(b"/rc/replay_cache\0aaaa")));
        std::fs::write(&path, "garbage").unwrap();
        assert_eq!(step(&cache, "/rc/replay_cache", "aaaa", 2), None);
        assert_eq!(step(&cache, "/rc/replay_cache", "aaaa", 2), Some(1));

        // Everything replayed, so stock replay; then the replayer cache is cleared (same
        // UUID and database): the replayed count read back from the state starts it afresh.
        assert_eq!(step_with(&cache, "/rc/c", "aaaa", 1, (0, 0), 900), Some(3));
        assert_eq!(step_with(&cache, "/rc/c", "aaaa", 1, (0, 0), 900), Some(3));
        assert_eq!(step_with(&cache, "/rc/c", "aaaa", 1, (600, 300), 0), Some(1));
        // A count that drops by one every other run (a shard key coming and going) never
        // restarts: three strikes per tier, then stock replay for good.
        let seen: Vec<u8> = (0..20).map(|n| step_with(&cache, "/rc/alt", "aaaa", 1, (10, 5), 5000 - n % 2).unwrap()).collect();
        assert_eq!(seen[..6], [1, 1, 1, 2, 2, 2]);
        assert!(seen[6..].iter().all(|&t| t == 3), "{seen:?}");
        // A record from before the count was kept still reads.
        let path = cache.join(format!("state-{:016x}", plan::fnv(b"/rc/c\0aaaa")));
        let old = std::fs::read_to_string(&path).unwrap().replace(" 1 0\n", " 1\n");
        std::fs::write(&path, old).unwrap();
        let state = State::lock(&cache, "/rc/c", "aaaa", [1, 0, 0, 0]).unwrap();
        assert_eq!(state.read().unwrap().unwrap().replayed, 0);
        drop(state);
        std::fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn prune_removes_only_our_old_files() {
        let dir = temp_dir("prune");
        let data = foz::whitelist_bytes([(6, 1)]);
        let old_whitelist = format!("whitelist-{:016x}.foz", plan::fnv(&data));
        publish(&dir.join(&old_whitelist), &data).unwrap();
        let temps = [
            old_whitelist.as_str(), "state-0000000000000001", "db-0000000000000001.bin",
            "deps-0000000000000001-1.bin", "deps-0000000000000001-2.bin",
        ].map(|base| crate::create_temp(&dir.join(base)).unwrap().0);
        let keep = dir.join("whitelist-0000000000000002.foz");
        std::fs::write(&keep, "x").unwrap();
        for f in [
            "measurements.tmp.csv", "measurements.tmp.0123456789abcdef", "whitelist-beamng-custom.foz",
            "whitelist-0123456789ABCDEF.foz", "whitelist-0000000000000001.foz.tmp.short", "state-1", "db-1.bin", "log", "other.foz",
            "deps-0000000000000001-3.bin.tmp.0123456789abcdef",
        ] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        let old_probe = format!("probe-{}", random_hex().unwrap());
        std::fs::create_dir(dir.join(&old_probe)).unwrap();
        std::fs::write(dir.join(&old_probe).join("empty.foz"), "x").unwrap();
        std::fs::create_dir(dir.join("probe-0000000000000002")).unwrap();
        std::fs::write(dir.join("probe-0000000000000002/mine"), "x").unwrap();
        std::fs::create_dir(dir.join("probe-custom")).unwrap();
        std::fs::write(dir.join("probe-custom/empty.foz"), "x").unwrap();
        std::fs::create_dir(dir.join("target")).unwrap();
        let target = dir.join("target/whitelist-0000000000000009.foz");
        std::fs::write(&target, "x").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(target.file_name().unwrap())).unwrap();
        std::os::unix::fs::symlink(dir.join("target"), dir.join("probe-0000000000000003")).unwrap();
        let ls = || {
            let mut v: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            v.sort();
            v
        };
        let before = ls();
        // Nothing is old yet.
        prune(&dir, None, SystemTime::now());
        assert_eq!(ls(), before);
        // Eight days on: our whitelists, temp files and probe dirs go, except the one issued
        // now, a probe dir with foreign content, symlinks and everything else.
        prune(&dir, Some(&keep), SystemTime::now() + Duration::from_secs(8 * 24 * 3600));
        let mut removed = vec![old_whitelist.as_str(), old_probe.as_str()];
        removed.extend(temps.iter().map(|p| p.file_name().unwrap().to_str().unwrap()));
        let expected: Vec<_> = before.into_iter().filter(|f| !removed.contains(&f.as_str())).collect();
        assert_eq!(ls(), expected);
        assert!(dir.join("probe-custom/empty.foz").exists());
        assert!(target.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn whitelists_are_never_replaced() {
        let dir = temp_dir("publish");
        let wl = dir.join("wl.foz");
        publish(&wl, b"one").unwrap();
        publish(&wl, b"one").unwrap();
        assert!(publish(&wl, b"two").is_err());
        assert_eq!(std::fs::read(&wl).unwrap(), b"one");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary files left");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

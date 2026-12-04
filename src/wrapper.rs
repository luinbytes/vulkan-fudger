//! Wrapper mode. The process Steam's fossilize_replay execs (`handoff`) does no I/O of its
//! own: it runs the planner as a memory-limited child under a deadline, reads its one-line
//! decision, and execs the original fossilize_replay whatever happens. All cache access,
//! logging and the driver probe happen in the child (`planner`).

use crate::foz::{self, TAG_APPINFO};
use crate::plan::{self, Issued};
use crate::{ORIGINAL_ENV, WRAPPER_ENV, argv, cache_dir, open_regular, publish, random_hex, read_regular, write_atomic};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// Internal subcommand that runs the planner.
pub const PLAN_CMD: &str = "__vulkan-fudger-plan";
const PLAN_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// Address-space limit of the planner. Planning the 5.68 GB BeamNG archive peaks at about
/// 0.3 GB resident; the rest is headroom for larger crowd databases.
const PLAN_AS_LIMIT: u64 = 2 << 30;
const MAX_DECISION: usize = 4096;
/// Application info, graphics, compute and raytracing pipelines.
const MASK_APPINFO_AND_PIPELINES: &str = "2c1";
const STATE_MAGIC: &str = "vulkan-fudger state 2";

unsafe extern "C" {
    static environ: *const *const libc::c_char;
}

/// Plans in a child process, then execs `original` with the planned arguments, falling back
/// to the arguments we were given. Only returns control to the OS by exec or exit(127).
pub fn handoff(original: OsString) -> ! {
    // A panic message must not block on a stalled stderr.
    std::panic::set_hook(Box::new(|_| {}));
    let args: Vec<OsString> = std::env::args_os().collect();
    let argv0 = args.first().cloned().unwrap_or_else(|| original.clone());
    let rest = args.get(1..).unwrap_or_default().to_vec();
    if std::env::var_os("VULKAN_FUDGER_DISABLE").is_none_or(|v| v != "1")
        && let Ok(Some(planned)) = std::panic::catch_unwind(|| plan_in_child(&original, &rest))
    {
        exec(&original, &argv0, &planned);
    }
    exec(&original, &argv0, &rest);
    eprintln!("vulkan-fudger: cannot exec original fossilize_replay {}: {}", original.to_string_lossy(), io::Error::last_os_error());
    std::process::exit(127);
}

/// Replaces this process with `path`, keeping the signal mask and dispositions, every
/// inherited fd and the environment, except `FOSSILIZE_REPLAY_WRAPPER` (which would loop
/// back to us). Returns only if exec fails.
fn exec(path: &OsStr, argv0: &OsStr, args: &[OsString]) {
    let c = |s: &OsStr| CString::new(s.as_bytes()).ok();
    let Some(path) = c(path) else { return };
    let Some(argv) = std::iter::once(argv0).chain(args.iter().map(OsString::as_os_str)).map(c).collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let mut argv: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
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
        libc::execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
    }
}

/// The planned argument list, or `None` to run the original one.
fn plan_in_child(original: &OsStr, args: &[OsString]) -> Option<Vec<OsString>> {
    let parent = std::process::id() as libc::pid_t;
    let mut cmd = Command::new("/proc/self/exe");
    cmd.arg(PLAN_CMD)
        .arg(original)
        .args(args)
        .env_remove(WRAPPER_ENV)
        .env_remove(ORIGINAL_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    unsafe { cmd.pre_exec(move || child_setup(parent, Some(PLAN_AS_LIMIT))) };
    let mut child = cmd.spawn().ok()?;
    let out = read_decision(&mut child, Instant::now() + PLAN_TIMEOUT);
    let _ = child.kill();
    // A child stuck in the kernel (stalled filesystem) may not die at once; don't wait for it.
    let reap_by = Instant::now() + Duration::from_secs(2);
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < reap_by {
        std::thread::sleep(Duration::from_millis(5));
    }
    let (mask, whitelist) = parse_decision(&out?)?;
    let args = args.iter().map(|a| a.to_str().map(String::from)).collect::<Option<Vec<_>>>()?;
    let mut planned = argv::single_database(&args).ok()?;
    planned.extend(["--on-disk-replay-whitelist".into(), whitelist, "--on-disk-replay-whitelist-mask".into(), mask]);
    Some(planned.into_iter().map(OsString::from).collect())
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

/// `W <hex mask> <absolute whitelist path>\n` -> (mask, path).
fn parse_decision(out: &[u8]) -> Option<(String, String)> {
    let line = std::str::from_utf8(out).ok()?.strip_prefix("W ")?.strip_suffix('\n')?;
    let (mask, path) = line.split_once(' ')?;
    let ok = !mask.is_empty() && mask.len() <= 8 && mask.bytes().all(|b| b.is_ascii_hexdigit());
    (ok && path.starts_with('/') && !path.contains(['\n', '\0'])).then(|| (mask.into(), path.into()))
}

/// Runs in a forked child before exec (async-signal-safe calls only): die with the parent,
/// let none of our fds above stderr (Steam's --shmem-fd/--control-fd) survive the exec, and
/// set the soft address-space limit to `as_limit`, or back to the hard limit.
fn child_setup(parent: libc::pid_t, as_limit: Option<u64>) -> io::Result<()> {
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 || libc::getppid() != parent {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) != 0 {
            let mut nofile = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            libc::getrlimit(libc::RLIMIT_NOFILE, &mut nofile);
            for fd in 3..nofile.rlim_cur.min(1 << 16) as i32 {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if libc::getrlimit(libc::RLIMIT_AS, &mut lim) != 0 {
            return Err(io::Error::last_os_error());
        }
        lim.rlim_cur = as_limit.map_or(lim.rlim_max, |l| l.min(lim.rlim_cur));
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

/// The planner child: `args` = original binary, then the replay arguments. Writes the
/// decision for `handoff` to stdout and logs it.
pub fn planner(args: &[OsString]) -> i32 {
    let decision = match args.split_first() {
        Some((original, rest)) => decide(original, rest),
        None => Err("no original binary".into()),
    };
    let (out, line) = match decision {
        Ok(Decision::Whitelist(mask, path, line)) => (format!("W {mask} {path}\n"), format!("whitelist {line}")),
        Ok(Decision::PassThrough(why)) => ("P\n".into(), format!("passthrough {why}")),
        Err(e) => ("P\n".into(), format!("fail-open {e}")),
    };
    log_line(&line);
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

fn decide(original: &OsStr, args: &[OsString]) -> Result<Decision, String> {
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
    let uuid = probe_uuid(original, r.device_index.as_deref(), &cache)?;

    let summaries = r
        .databases
        .iter()
        .map(|db| plan::cached_summary(Path::new(db), &cache).map_err(|e| format!("{db}: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    let locals: Vec<_> = r.implicit.iter().map(|&i| &summaries[i]).collect();
    let crowd = &summaries[crowd_index];
    let tiers = plan::compute_tiers(&locals, &[crowd]);
    if !tiers.has_links {
        return pass("no application links in databases");
    }
    // fossilize_replay creates its device from the first application info it replays. Keep
    // it this machine's by whitelisting only our application infos.
    let my_apps: Vec<u64> = tiers.mine.iter().copied().filter(|a| crowd.apps.binary_search(a).is_ok()).collect();
    if !tiers.mine.is_empty() && my_apps.is_empty() {
        return pass("no local application info in the crowd database");
    }
    let mask = if my_apps.is_empty() { "pipeline" } else { MASK_APPINFO_AND_PIPELINES };
    let done = plan::replayed(&base, &uuid).map_err(|e| format!("replayer cache: {e}"))?;
    let pending = |v: &[foz::Key]| v.iter().filter(|k| !done.contains(k)).count() as u64;
    let (p1, p2) = (pending(&tiers.t1), pending(&tiers.t2));

    let Some(issued) = next_tier(&cache, &base, &uuid, p1, p2, max)? else {
        return pass(&format!("unreadable or invalid state for {base} {uuid}; replaced, stock replay from now on"));
    };
    let line = format!(
        "tier={} strikes={} issued={} t0={} t1={} t2={} pending1={p1} pending2={p2} replayed={} total={} apps={} uuid={uuid} cache={base} plan_ms={}",
        issued.tier,
        issued.strikes,
        issued.count,
        tiers.t0.len(),
        tiers.t1.len(),
        tiers.t2.len(),
        done.len(),
        tiers.total,
        my_apps.len(),
        start.elapsed().as_millis()
    );
    if issued.tier >= 3 {
        return Ok(Decision::PassThrough(line));
    }
    let data = foz::whitelist_bytes(my_apps.iter().map(|&a| (TAG_APPINFO, a)).chain(tiers.upto(issued.tier)));
    // Content-addressed and never replaced, so a running replay never sees its whitelist change.
    let wl = cache.join(format!("whitelist-{:016x}.foz", plan::fnv(&data)));
    publish(&wl, &data).map_err(|e| format!("{}: {e}", wl.display()))?;
    let wl = wl.into_os_string().into_string().map_err(|_| "non-UTF-8 cache path")?;
    if wl.contains('\n') {
        return Err("newline in cache path".into());
    }
    Ok(Decision::Whitelist(mask, wl, line))
}

/// Absolute replayer-cache base with its directory canonicalised.
fn canonical_base(base: &str) -> Result<String, String> {
    let p = Path::new(base);
    let name = p.file_name().ok_or("no file name")?;
    let dir = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let dir = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    dir.join(name).into_os_string().into_string().map_err(|_| "non-UTF-8 path".into())
}

/// Reads, updates and records the escalation state for (`base`, `uuid`) under the cache
/// lock. `Ok(None)`: the stored state was unreadable or invalid; it is replaced by a
/// stock-replay record, so escalation never silently restarts.
fn next_tier(cache: &Path, base: &str, uuid: &str, p1: u64, p2: u64, max: u8) -> Result<Option<Issued>, String> {
    let lock_path = cache.join("lock");
    let lock = open_regular(&lock_path, OpenOptions::new().write(true).create(true))
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("lock: {}", io::Error::last_os_error()));
    }
    let path = cache.join(format!("state-{:016x}", plan::fnv(format!("{base}\0{uuid}").as_bytes())));
    let (issued, valid) = match read_state(&path, base, uuid) {
        Ok(prev) => (plan::choose_tier(p1, p2, prev, max), true),
        Err(()) => (Issued { tier: 3, pending: 0, strikes: 0, count: 1 }, false),
    };
    let Issued { tier, pending, strikes, count } = issued;
    write_atomic(&path, |f| write!(f, "{STATE_MAGIC}\n{uuid}\n{base}\n{tier} {pending} {strikes} {count}\n"))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(valid.then_some(issued))
}

/// `Ok(None)` when there is no state yet; `Err` when it exists but is unusable.
fn read_state(path: &Path, base: &str, uuid: &str) -> Result<Option<Issued>, ()> {
    let data = match read_regular(path, 16 << 10) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        r => r.map_err(drop)?,
    };
    let text = String::from_utf8(data).map_err(drop)?;
    let lines: Vec<&str> = text.split_terminator('\n').collect();
    let [STATE_MAGIC, u, b, nums] = lines[..] else { return Err(()) };
    if u != uuid || b != base {
        return Err(());
    }
    let f: Vec<&str> = nums.split(' ').collect();
    let [t, p, s, c] = f[..] else { return Err(()) };
    let issued = Issued {
        tier: t.parse().map_err(drop)?,
        pending: p.parse().map_err(drop)?,
        strikes: s.parse().map_err(drop)?,
        count: c.parse().map_err(drop)?,
    };
    if !(1..=3).contains(&issued.tier) {
        return Err(());
    }
    Ok(Some(issued))
}

/// The driver's pipelineCacheUUID as Fossilize spells it in replayer cache file names.
/// Runs the original binary on an empty archive and reads the header of the pipeline
/// cache it saves (the replayer cache file itself is only created once a pipeline replays).
fn probe_uuid(original: &OsStr, device_index: Option<&str>, cache: &Path) -> Result<String, String> {
    let dir = cache.join(format!("probe-{}", random_hex().map_err(|e| e.to_string())?));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let (db, pc) = (dir.join("empty.foz"), dir.join("pipeline_cache.bin"));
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
        unsafe { cmd.pre_exec(move || child_setup(parent, None)) };
        let mut child = cmd.spawn().map_err(|e| format!("probe spawn: {e}"))?;
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let status = loop {
            if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
                break s;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err("probe timed out".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if !status.success() {
            return Err(format!("probe {status}"));
        }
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
        // Only the exact 32-byte version-one header.
        for (i, v) in [(0, 0x21), (0, 0x10), (4, 2)] {
            let mut bad = pc;
            bad[i] = v;
            assert!(uuid_from_pipeline_cache(&bad).is_err());
        }
    }

    #[test]
    fn decision_line() {
        assert_eq!(parse_decision(b"W 2c1 /c/wl.foz\n"), Some(("2c1".into(), "/c/wl.foz".into())));
        assert_eq!(parse_decision(b"W 2c1 /c/a b.foz\n"), Some(("2c1".into(), "/c/a b.foz".into())));
        for bad in [&b"P\n"[..], b"W 2c1 /c/wl.foz", b"W 2c1 rel.foz\n", b"W zz /c/wl.foz\n", b"W 2c1 /c/w\nl\n", b""] {
            assert_eq!(parse_decision(bad), None);
        }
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

    #[test]
    fn state_is_per_cache_and_uuid() {
        let cache = temp_dir("state");
        // Two drivers alternating on one replayer cache, neither making progress: each
        // escalates after three strikes on its own record (they used to overwrite one shared
        // record and stay at tier 1 forever).
        let mut seen = vec![];
        for _ in 0..4 {
            for uuid in ["aaaa", "bbbb"] {
                seen.push(next_tier(&cache, "/rc/replay_cache", uuid, 10, 5, 3).unwrap().unwrap().tier);
            }
        }
        assert_eq!(seen, [1, 1, 1, 1, 1, 1, 2, 2]);
        // Another replayer cache with the same UUID starts fresh.
        assert_eq!(next_tier(&cache, "/rc2/replay_cache", "aaaa", 10, 5, 3).unwrap().unwrap().tier, 1);

        // Invalid state: pass through once and replace it; never restart at tier 1.
        let path = cache.join(format!("state-{:016x}", plan::fnv(b"/rc/replay_cache\0aaaa")));
        std::fs::write(&path, "garbage").unwrap();
        assert_eq!(next_tier(&cache, "/rc/replay_cache", "aaaa", 10, 5, 3).unwrap(), None);
        assert_eq!(next_tier(&cache, "/rc/replay_cache", "aaaa", 10, 5, 3).unwrap().unwrap().tier, 3);
        std::fs::remove_dir_all(cache).unwrap();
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

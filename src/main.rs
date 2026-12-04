mod argv;
mod foz;
mod install;
mod plan;

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

const WRAPPER_ENV: &str = "FOSSILIZE_REPLAY_WRAPPER";
const ORIGINAL_ENV: &str = "FOSSILIZE_REPLAY_WRAPPER_ORIGINAL_APP";
const PLAN_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

const USAGE: &str = "\
vulkan-fudger: prioritises Steam's Vulkan shader pre-caching (runs as FOSSILIZE_REPLAY_WRAPPER)

usage:
  vulkan-fudger stats <db>... [--local <db>]...
  vulkan-fudger plan [--local <db>]... [--tier 1|2] -o <whitelist.foz> <db>...
  vulkan-fudger install|uninstall|status [--dry-run]

env (wrapper mode): VULKAN_FUDGER_DISABLE=1, VULKAN_FUDGER_MAX_TIER=1|2|3 (default 3)";

fn main() {
    if let Some(original) = std::env::var_os(ORIGINAL_ENV) {
        wrapper(original);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("stats") => stats(&args[1..]),
        Some("plan") => plan_cmd(&args[1..]),
        Some(cmd @ ("install" | "uninstall" | "status")) => install::run(cmd, &args[1..]),
        _ => Err(USAGE.into()),
    };
    if let Err(e) = result {
        eprintln!("{e}");
        exit(2);
    }
}

pub fn cache_dir() -> Result<PathBuf, String> {
    let base = match std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => PathBuf::from(std::env::var_os("HOME").ok_or("HOME not set")?).join(".cache"),
    };
    Ok(base.join("vulkan-fudger"))
}

/// Writes `path` via a temporary file in the same directory and a rename.
pub fn write_atomic(path: &Path, fill: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}.{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let result = File::create(&tmp).and_then(|mut f| fill(&mut f)).and_then(|_| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn log_line(line: &str) {
    let Ok(dir) = cache_dir() else { return };
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let _ = std::fs::create_dir_all(&dir).and_then(|_| {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("log"))?;
        writeln!(f, "{now} pid={} {line}", std::process::id())
    });
}

enum Decision {
    /// Replacement argv and log line.
    Exec(Vec<String>, String),
    PassThrough(String),
}

/// Wrapper mode: plan, then exec the original fossilize_replay. Any failure, panic or
/// timeout in planning execs it with its argv untouched.
fn wrapper(original: OsString) -> ! {
    let args: Vec<OsString> = std::env::args_os().collect();
    let argv0 = args.first().cloned().unwrap_or_else(|| original.clone());
    let rest = args.get(1..).unwrap_or_default().to_vec();
    let (tx, rx) = std::sync::mpsc::channel();
    let (orig, plan_args) = (original.clone(), rest.clone());
    let spawned = std::thread::Builder::new().spawn(move || {
        let _ = tx.send(decide(&orig, &plan_args));
    });
    let decision = match spawned {
        Err(e) => Err(format!("thread: {e}")),
        Ok(_) => rx.recv_timeout(PLAN_TIMEOUT).unwrap_or_else(|e| Err(format!("planning aborted: {e}"))),
    };
    let mut argv: Vec<OsString> = rest;
    match decision {
        Ok(Decision::Exec(args, line)) => {
            log_line(&format!("whitelist {line}"));
            argv = args.into_iter().map(OsString::from).collect();
        }
        Ok(Decision::PassThrough(why)) => log_line(&format!("passthrough {why}")),
        Err(e) => log_line(&format!("fail-open {e}")),
    }
    let err = Command::new(&original)
        .arg0(argv0)
        .args(&argv)
        .env_remove(WRAPPER_ENV)
        .env_remove(ORIGINAL_ENV)
        .exec();
    eprintln!("vulkan-fudger: cannot exec original fossilize_replay {}: {err}", original.to_string_lossy());
    exit(127);
}

fn decide(original: &OsStr, args: &[OsString]) -> Result<Decision, String> {
    let start = Instant::now();
    if std::env::var_os("VULKAN_FUDGER_DISABLE").is_some_and(|v| v == "1") {
        return Ok(Decision::PassThrough("VULKAN_FUDGER_DISABLE=1".into()));
    }
    let Some(args) = args.iter().map(|a| a.to_str().map(String::from)).collect::<Option<Vec<_>>>() else {
        return Ok(Decision::PassThrough("non-UTF-8 argument".into()));
    };
    let r = match argv::classify(&args) {
        Ok(r) => r,
        Err(why) => return Ok(Decision::PassThrough(why)),
    };
    let single = argv::without_implicit(&args, &r.implicit);
    if argv::classify(&single).map(|s| s.databases.len()) != Ok(1) {
        return Ok(Decision::PassThrough("need exactly one non-local database for a whitelist".into()));
    }
    let max = match std::env::var("VULKAN_FUDGER_MAX_TIER") {
        Err(_) => 3,
        Ok(v) => v.parse().ok().filter(|m| (1..=3).contains(m)).ok_or(format!("bad VULKAN_FUDGER_MAX_TIER={v}"))?,
    };
    let cache = cache_dir()?;
    std::fs::create_dir_all(&cache).map_err(|e| format!("{}: {e}", cache.display()))?;
    let uuid = probe_uuid(original, r.device_index.as_deref(), &cache)?;

    let summaries = r
        .databases
        .iter()
        .map(|db| plan::cached_summary(Path::new(db), &cache).map_err(|e| format!("{db}: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    let (locals, replayed_dbs): (Vec<_>, Vec<_>) = summaries.iter().enumerate().partition(|(i, _)| r.implicit.contains(i));
    let tiers = plan::compute_tiers(
        &locals.into_iter().map(|(_, s)| s).collect::<Vec<_>>(),
        &replayed_dbs.into_iter().map(|(_, s)| s).collect::<Vec<_>>(),
    );
    if !tiers.has_links {
        return Ok(Decision::PassThrough("no application links in databases".into()));
    }
    let done = plan::replayed(&r.replayer_cache, &uuid).map_err(|e| format!("replayer cache: {e}"))?;
    let pending = |v: &[foz::Key]| v.iter().filter(|k| !done.contains(k)).count() as u64;
    let (p1, p2) = (pending(&tiers.t1), pending(&tiers.t2));

    let key = plan::fnv(r.replayer_cache.as_bytes());
    let state_path = cache.join(format!("state-{key:016x}"));
    let prev = read_state(&state_path, &uuid);
    let issued = plan::choose_tier(p1, p2, prev, max);
    let line = format!(
        "tier={} strikes={} t0={} t1={} t2={} pending1={p1} pending2={p2} replayed={} total={} uuid={uuid} cache={} plan_ms={}",
        issued.tier,
        issued.strikes,
        tiers.t0.len(),
        tiers.t1.len(),
        tiers.t2.len(),
        done.len(),
        tiers.total,
        r.replayer_cache,
        start.elapsed().as_millis()
    );
    let wl = cache.join(format!("whitelist-{key:016x}.foz"));
    if issued.tier < 3 {
        foz::write_whitelist(&wl, tiers.upto(issued.tier)).map_err(|e| format!("{}: {e}", wl.display()))?;
    }
    write_atomic(&state_path, |f| writeln!(f, "{uuid} {} {} {}", issued.tier, issued.pending, issued.strikes))
        .map_err(|e| format!("{}: {e}", state_path.display()))?;
    if issued.tier >= 3 {
        return Ok(Decision::PassThrough(line));
    }
    let mut argv = single;
    argv.extend(["--on-disk-replay-whitelist".into(), wl.to_str().ok_or("non-UTF-8 cache path")?.to_string()]);
    argv.extend(["--on-disk-replay-whitelist-mask".into(), "pipeline".into()]);
    Ok(Decision::Exec(argv, line))
}

/// Last issued tier, if recorded for the same driver UUID.
fn read_state(path: &Path, uuid: &str) -> Option<plan::Issued> {
    let s = std::fs::read_to_string(path).ok()?;
    let mut f = s.split_whitespace();
    (f.next()? == uuid).then_some(())?;
    Some(plan::Issued { tier: f.next()?.parse().ok()?, pending: f.next()?.parse().ok()?, strikes: f.next()?.parse().ok()? })
}

/// The driver's pipelineCacheUUID as Fossilize spells it in replayer cache file names.
/// Runs the original binary on an empty archive and reads the header of the pipeline
/// cache it saves (the replayer cache file itself is only created once a pipeline replays).
fn probe_uuid(original: &OsStr, device_index: Option<&str>, cache: &Path) -> Result<String, String> {
    let dir = cache.join(format!("probe-{}", std::process::id()));
    let result = (|| {
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("empty.foz");
        let pc = dir.join("pipeline_cache.bin");
        std::fs::write(&db, foz::empty_archive()).map_err(|e| e.to_string())?;
        let mut cmd = Command::new(original);
        cmd.arg(&db).arg("--on-disk-pipeline-cache").arg(&pc);
        if let Some(d) = device_index {
            cmd.args(["--device-index", d]);
        }
        let mut child = cmd
            .env_remove(WRAPPER_ENV)
            .env_remove(ORIGINAL_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("probe spawn: {e}"))?;
        let deadline = Instant::now() + PROBE_TIMEOUT;
        while child.try_wait().map_err(|e| e.to_string())?.is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err("probe timed out".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        uuid_from_pipeline_cache(&std::fs::read(&pc).map_err(|e| format!("probe produced no pipeline cache: {e}"))?)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn uuid_from_pipeline_cache(data: &[u8]) -> Result<String, String> {
    // VkPipelineCacheHeaderVersionOne: u32 size, u32 version (1), u32 vendor, u32 device, u8 uuid[16].
    let word = |i: usize| data.get(i..i + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    if data.len() < 32 || word(0).is_none_or(|s| s < 32) || word(4) != Some(1) {
        return Err("unexpected pipeline cache header".into());
    }
    // Fossilize writes the low nibble of each byte first.
    const HEX: &[u8; 16] = b"0123456789abcdef";
    Ok(data[16..32].iter().flat_map(|b| [HEX[(b & 15) as usize] as char, HEX[(b >> 4) as usize] as char]).collect())
}

/// Splits `--local <db>`, `--tier N`, `-o <path>` and positional databases.
struct DbArgs {
    locals: Vec<String>,
    dbs: Vec<String>,
    tier: u8,
    out: Option<String>,
}

fn db_args(args: &[String], allow_plan: bool) -> Result<DbArgs, String> {
    let mut a = DbArgs { locals: vec![], dbs: vec![], tier: 1, out: None };
    let mut it = args.iter();
    while let Some(x) = it.next() {
        let mut val = || it.next().cloned().ok_or(format!("{x} needs a value\n\n{USAGE}"));
        match x.as_str() {
            "--local" => a.locals.push(val()?),
            "--tier" if allow_plan => {
                a.tier = val()?.parse().ok().filter(|t| (1..=2).contains(t)).ok_or("--tier must be 1 or 2")?
            }
            "-o" if allow_plan => a.out = Some(val()?),
            s if s.starts_with('-') => return Err(format!("unknown option {s}\n\n{USAGE}")),
            _ => a.dbs.push(x.clone()),
        }
    }
    if a.dbs.is_empty() {
        return Err(format!("no database given\n\n{USAGE}"));
    }
    Ok(a)
}

fn load(a: &DbArgs) -> Result<(Vec<plan::Summary>, plan::Tiers), String> {
    let cache = cache_dir()?;
    let paths: Vec<&String> = a.locals.iter().chain(&a.dbs).collect();
    let summaries = paths
        .iter()
        .map(|p| plan::cached_summary(Path::new(p), &cache).map_err(|e| format!("{p}: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    let (locals, dbs) = summaries.split_at(a.locals.len());
    let tiers = plan::compute_tiers(&locals.iter().collect::<Vec<_>>(), &dbs.iter().collect::<Vec<_>>());
    Ok((summaries, tiers))
}

fn stats(args: &[String]) -> Result<(), String> {
    let a = db_args(args, false)?;
    let start = Instant::now();
    let (summaries, t) = load(&a)?;
    let ms = start.elapsed().as_millis();
    const NAMES: [&str; foz::TAG_COUNT] = [
        "application info", "sampler", "descriptor set layout", "pipeline layout", "shader module",
        "render pass", "graphics pipeline", "compute pipeline", "application blob link", "raytracing pipeline",
    ];
    for (path, s) in a.locals.iter().chain(&a.dbs).zip(&summaries) {
        println!("{path}");
        for (name, n) in NAMES.iter().zip(s.counts) {
            println!("  {name:<24}{n:>12}");
        }
    }
    let pct = |n: usize| 100.0 * n as f64 / t.total.max(1) as f64;
    println!("\napplication buckets (distinct pipelines linked, % of all):");
    for &(app, n) in &t.buckets {
        let mine = if t.mine.binary_search(&app).is_ok() { "  <- local" } else { "" };
        println!("  {app:016x}{n:>12}{:>8.2}%{mine}", pct(n));
    }
    println!("\ntiers (% of {} distinct pipelines):", t.total);
    let popular = if t.mine.is_empty() { "popular (>= 2 apps)" } else { "popular (>= 2 apps, local bucket)" };
    for (name, n) in [
        ("T0 personal (local capture)", t.t0.len()),
        (popular, t.t1.len()),
        ("T2 rest of local bucket", t.t2.len()),
        ("whitelist T0..T1", t.upto(1).count()),
        ("whitelist T0..T2", t.upto(2).count()),
        ("popular, any bucket", t.popular_any),
        ("T3 all", t.total),
    ] {
        println!("  {name:<36}{n:>10}{:>8.2}%", pct(n));
    }
    println!("\nplanning took {ms} ms");
    Ok(())
}

fn plan_cmd(args: &[String]) -> Result<(), String> {
    let a = db_args(args, true)?;
    let out = a.out.clone().ok_or(format!("-o <whitelist.foz> is required\n\n{USAGE}"))?;
    let (_, t) = load(&a)?;
    if !t.has_links {
        return Err("databases contain no application links; nothing to prioritise".into());
    }
    let n = t.upto(a.tier).count();
    foz::write_whitelist(Path::new(&out), t.upto(a.tier)).map_err(|e| format!("{out}: {e}"))?;
    println!("wrote {out}: tier {} whitelist, {n} pipelines", a.tier);
    println!("use: fossilize_replay ... --on-disk-replay-whitelist {out} --on-disk-replay-whitelist-mask pipeline");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn uuid_nibble_order_matches_fossilize() {
        // Header saved by NVIDIA 615.78 on an RTX 3060; Steam names the cache replay_cache.06985ededc91087ff6c975eefa1448b9.foz.
        let mut pc = vec![0x20, 0, 0, 0, 1, 0, 0, 0, 0xde, 0x10, 0, 0, 0x04, 0x25, 0, 0];
        pc.extend([0x60, 0x89, 0xe5, 0xed, 0xcd, 0x19, 0x80, 0xf7, 0x6f, 0x9c, 0x57, 0xee, 0xaf, 0x41, 0x84, 0x9b]);
        assert_eq!(super::uuid_from_pipeline_cache(&pc).unwrap(), "06985ededc91087ff6c975eefa1448b9");
        assert!(super::uuid_from_pipeline_cache(&pc[..20]).is_err());
    }
}

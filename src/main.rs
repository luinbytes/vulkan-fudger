// No Rust runtime start-up: it would set SIGPIPE to ignored and reopen closed standard fds,
// and the original fossilize_replay must inherit both exactly as Steam left them.
#![cfg_attr(not(test), no_main)]
#![cfg_attr(test, allow(dead_code))]

mod argv;
mod foz;
mod install;
mod plan;
mod wrapper;

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

const WRAPPER_ENV: &str = "FOSSILIZE_REPLAY_WRAPPER";
const ORIGINAL_ENV: &str = "FOSSILIZE_REPLAY_WRAPPER_ORIGINAL_APP";

const USAGE: &str = "\
vulkan-fudger: prioritises Steam's Vulkan shader pre-caching (runs as FOSSILIZE_REPLAY_WRAPPER)

usage:
  vulkan-fudger stats <db>... [--local <db>]...
  vulkan-fudger plan [--local <db>]... [--tier 1|2] -o <whitelist.foz> <db>...
  vulkan-fudger install|uninstall|status [--dry-run]

env (wrapper mode): VULKAN_FUDGER_DISABLE=1, VULKAN_FUDGER_MAX_TIER=1|2|3 (default 3)";

#[cfg(not(test))]
#[unsafe(no_mangle)]
extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    use std::{ffi::OsString, process::exit};
    if let Some(original) = std::env::var_os(ORIGINAL_ENV) {
        wrapper::handoff(original);
    }
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == wrapper::PLAN_CMD) {
        exit(wrapper::planner(&args[1..]));
    }
    let Some(args) = args.into_iter().map(|a| a.into_string().ok()).collect::<Option<Vec<String>>>() else {
        eprintln!("non-UTF-8 argument");
        exit(2);
    };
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
    exit(0);
}

/// `$XDG_CACHE_HOME/vulkan-fudger`, else `$HOME/.cache/vulkan-fudger`; relative values are ignored.
pub fn cache_path() -> Result<PathBuf, String> {
    let abs = |var| std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = abs("XDG_CACHE_HOME").or_else(|| abs("HOME").map(|h| h.join(".cache")));
    Ok(base.ok_or("neither XDG_CACHE_HOME nor HOME is an absolute path")?.join("vulkan-fudger"))
}

/// Creates the cache directory (0700) and returns it, refusing a symlink or a directory
/// someone else owns.
pub fn cache_dir() -> Result<PathBuf, String> {
    let dir = cache_path()?;
    let err = |e: io::Error| format!("{}: {e}", dir.display());
    std::fs::create_dir_all(dir.parent().unwrap()).map_err(err)?;
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(err(e)),
        _ => {}
    }
    let m = std::fs::symlink_metadata(&dir).map_err(err)?;
    if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } {
        return Err(format!("{}: not a directory owned by this user", dir.display()));
    }
    Ok(dir)
}

/// 16 hex digits from the kernel's random source, for names nobody can predict.
pub fn random_hex() -> io::Result<String> {
    let mut b = [0u8; 8];
    if unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), 0) } != b.len() as isize {
        return Err(io::Error::last_os_error());
    }
    Ok(format!("{:016x}", u64::from_ne_bytes(b)))
}

/// Creates a fresh temporary file next to `path` (O_EXCL, O_NOFOLLOW, close-on-exec).
fn create_temp(path: &Path) -> io::Result<(PathBuf, File)> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", random_hex()?));
    let f = OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    Ok((tmp.into(), f))
}

/// Writes `path` via a fresh temporary file in the same directory and a rename.
pub fn write_atomic(path: &Path, fill: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let (tmp, mut f) = create_temp(path)?;
    let result = fill(&mut f).and_then(|_| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Makes `data` visible at `path` without ever replacing an existing file. Succeeds if
/// `path` already holds exactly `data`.
pub fn publish(path: &Path, data: &[u8]) -> io::Result<()> {
    let same = || match read_regular(path, data.len() as u64) {
        Ok(old) if old == data => Ok(()),
        Ok(_) => Err(io::Error::other("exists with different content")),
        Err(e) => Err(e),
    };
    match same() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        r => return r,
    }
    let (tmp, mut f) = create_temp(path)?;
    let result = f.write_all(data).and_then(|_| std::fs::hard_link(&tmp, path));
    let _ = std::fs::remove_file(&tmp);
    match result {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => same(),
        r => r,
    }
}

/// Opens a regular file without following a final symlink or blocking on a FIFO.
pub fn open_regular(path: &Path, opts: &mut OpenOptions) -> io::Result<File> {
    let f = opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(f)
}

/// Reads a regular file of at most `max` bytes.
pub fn read_regular(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut v = Vec::new();
    open_regular(path, OpenOptions::new().read(true))?.take(max + 1).read_to_end(&mut v)?;
    if v.len() as u64 > max {
        return Err(io::Error::other("file too large"));
    }
    Ok(v)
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

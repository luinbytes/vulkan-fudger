//! install / uninstall / status of the FOSSILIZE_REPLAY_WRAPPER hook.

use crate::{WRAPPER_ENV, create_new, open_regular, read_regular, write_atomic};
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const FLATPAK_STEAM: &str = "com.valvesoftware.Steam";

struct Paths {
    home: PathBuf,
    bin: PathBuf,
    conf: PathBuf,
    /// Copy inside the Flatpak Steam app directory, which its sandbox can see at the same path.
    flatpak_bin: PathBuf,
    flatpak_log: PathBuf,
    /// Flatpak's per-user installation, where `flatpak override --user` writes.
    flatpak_user: PathBuf,
    /// Flatpak Steam's override file in it.
    flatpak_override: PathBuf,
}

fn paths() -> Result<Paths, String> {
    paths_from(&|var| std::env::var_os(var))
}

fn paths_from(env: &dyn Fn(&str) -> Option<OsString>) -> Result<Paths, String> {
    let abs = |var| env(var).map(PathBuf::from).filter(|p| p.is_absolute());
    let home = abs("HOME").ok_or("HOME is not an absolute path")?;
    // Flatpak takes these relative to its working directory, so its override file would not
    // be the one checked here.
    for var in ["FLATPAK_USER_DIR", "XDG_DATA_HOME"] {
        if env(var).is_some_and(|v| !v.is_empty() && !Path::new(&v).is_absolute()) {
            return Err(format!("{var} is not an absolute path; set it to one or unset it, then rerun."));
        }
    }
    let config = abs("XDG_CONFIG_HOME").unwrap_or(home.join(".config"));
    let data = abs("XDG_DATA_HOME").unwrap_or(home.join(".local/share"));
    let app = home.join(".var/app").join(FLATPAK_STEAM);
    let flatpak_user = abs("FLATPAK_USER_DIR").unwrap_or(data.join("flatpak"));
    Ok(Paths {
        home: home.clone(),
        bin: home.join(".local/bin/vulkan-fudger"),
        conf: config.join("environment.d/50-vulkan-fudger.conf"),
        flatpak_bin: app.join(".local/bin/vulkan-fudger"),
        flatpak_log: app.join("cache/vulkan-fudger/log"),
        flatpak_override: flatpak_user.join("overrides").join(FLATPAK_STEAM),
        flatpak_user,
    })
}

/// Refuses unless every file install or uninstall writes resolves inside HOME.
fn check_destinations(p: &Paths, flatpak: bool) -> Result<(), String> {
    let mut targets = vec![&p.bin, &p.conf];
    if flatpak {
        targets.extend([&p.flatpak_bin, &p.flatpak_override]);
    }
    targets.into_iter().try_for_each(|t| inside_home(&p.home, t))
}

/// `flatpak override` for our entry, told to use the per-user directory checked here.
fn override_command(p: &Paths) -> Vec<String> {
    vec![
        "env".into(),
        format!("FLATPAK_USER_DIR={}", p.flatpak_user.display()),
        "flatpak".into(),
        "override".into(),
        "--user".into(),
        format!("--env={WRAPPER_ENV}={}", p.flatpak_bin.display()),
        FLATPAK_STEAM.into(),
    ]
}

/// Refuses `path` unless it resolves, through any symlinks that exist so far, inside `home`.
fn inside_home(home: &Path, path: &Path) -> Result<(), String> {
    let refuse = || Err(format!("refusing {}: it is not inside HOME ({})", path.display(), home.display()));
    if path.components().any(|c| c == std::path::Component::ParentDir) {
        return refuse();
    }
    let home = std::fs::canonicalize(home).map_err(|e| format!("HOME {}: {e}", home.display()))?;
    let (mut existing, mut rest) = (path.to_path_buf(), PathBuf::new());
    let resolved = loop {
        match std::fs::canonicalize(&existing) {
            Ok(p) => break p.join(rest),
            Err(_) => {
                let Some(name) = existing.file_name() else { return refuse() };
                rest = Path::new(name).join(rest);
                existing.pop();
            }
        }
    };
    if resolved.starts_with(&home) { Ok(()) } else { refuse() }
}

/// Size and FNV-1a hash of an installed binary, recorded so uninstall removes only that file.
fn digest(data: &[u8]) -> String {
    format!("{}-{:016x}", data.len(), crate::plan::fnv(data))
}

fn file_digest(path: &Path) -> Option<String> {
    read_regular(path, 256 << 20).ok().map(|d| digest(&d))
}

/// How install places the binary at `dest`: `None` when it already holds the binary being
/// installed, `Some(false)` to create it, `Some(true)` to replace it. Only a destination
/// install `recorded` is replaced, and only while it holds the recorded binary or the one
/// being installed (a run that stopped before updating the record).
fn placement(dest: &Path, digest: &str, recorded: Option<&str>) -> Result<Option<bool>, String> {
    if dest.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(Some(false));
    }
    match (recorded, file_digest(dest)) {
        (Some(_), Some(d)) if d == digest => Ok(None),
        (Some(r), Some(d)) if d == r => Ok(Some(true)),
        _ => Err(format!("{} already exists and is not a binary install recorded; not replacing it. Move it away, then rerun.", dest.display())),
    }
}

/// `Copy` and `Write` replace the destination when the flag is set, and otherwise create it,
/// failing if it appeared since it was checked.
enum Action {
    Copy(PathBuf, PathBuf, bool),
    Write(PathBuf, String, bool),
    /// Replaces `path`, keeping its mode, only while it still holds `before`.
    Edit { path: PathBuf, before: String, after: String, mode: u32 },
    Remove(PathBuf),
    Run(Vec<String>),
}

impl Action {
    fn describe(&self) -> String {
        match self {
            Action::Copy(from, to, _) => format!("copy {} -> {}", from.display(), to.display()),
            Action::Write(p, c, _) => format!("write {}: {}", p.display(), c.trim_end().replace('\n', " / ")),
            Action::Edit { path, before, after, .. } => {
                format!("remove {} line(s) from {}", before.lines().count() - after.lines().count(), path.display())
            }
            Action::Remove(p) => format!("remove {}", p.display()),
            Action::Run(argv) => format!("run {}", argv.join(" ")),
        }
    }

    fn apply(&self) -> Result<(), String> {
        let mkparent = |p: &Path| std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string());
        let res = match self {
            Action::Copy(from, to, replace) => {
                mkparent(to)?;
                let data = std::fs::read(from).map_err(|e| e.to_string())?;
                let fill = |f: &mut std::fs::File| {
                    std::io::Write::write_all(f, &data)?;
                    f.set_permissions(std::fs::Permissions::from_mode(0o755))
                };
                if *replace { write_atomic(to, fill) } else { create_new(to, fill) }
            }
            Action::Write(p, c, replace) => {
                mkparent(p)?;
                let fill = |f: &mut std::fs::File| std::io::Write::write_all(f, c.as_bytes());
                if *replace { write_atomic(p, fill) } else { create_new(p, fill) }
            }
            Action::Edit { path, before, after, mode } => write_atomic(path, |f| {
                f.set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))?;
                std::io::Write::write_all(f, after.as_bytes())?;
                // Flatpak rewrites the file without a lock.
                if read_regular(path, 1 << 20)? != before.as_bytes() {
                    return Err(std::io::Error::other("it changed while uninstalling; nothing changed, rerun"));
                }
                Ok(())
            }),
            Action::Remove(p) => std::fs::remove_file(p),
            Action::Run(argv) => match Command::new(&argv[0]).args(&argv[1..]).status() {
                Ok(s) if s.success() => Ok(()),
                Ok(s) => return Err(format!("{} failed: {s}", argv.join(" "))),
                Err(e) => Err(e),
            },
        };
        res.map_err(|e| format!("{}: {e}", self.describe()))
    }
}

/// Looks for the app in Flatpak's system and per-user installations without running
/// `flatpak`, which initialises its user directory and so would write during a dry run.
/// install.sh applies the same rule.
fn flatpak_steam_installed(p: &Paths) -> bool {
    [Path::new("/var/lib/flatpak"), &p.flatpak_user].iter().any(|d| d.join("app").join(FLATPAK_STEAM).is_dir())
}

/// Flatpak Steam's per-user override file and its mode, read directly: `flatpak override
/// --show` reports an unreadable file as no override, and Flatpak has no command that
/// removes one variable.
fn read_override(p: &Paths) -> Result<Option<(String, u32)>, String> {
    let path = &p.flatpak_override;
    match read_regular(path, 1 << 20) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        r => r
            .and_then(|d| String::from_utf8(d).map_err(std::io::Error::other))
            .and_then(|t| Ok(Some((t, std::fs::symlink_metadata(path)?.permissions().mode()))))
            .map_err(|e| format!("{}: {e}", path.display())),
    }
}

/// Each line of a keyfile with its line end, the line without it, and the group it is in.
fn keyfile_lines(text: &str) -> impl Iterator<Item = (&str, &str, &str)> {
    let mut group = "";
    text.split_inclusive('\n').map(move |raw| {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        if let Some(g) = line.trim().strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            group = g;
        }
        (group, raw, line)
    })
}

/// The override lines that set `FOSSILIZE_REPLAY_WRAPPER`, as written.
fn wrapper_lines(text: &str) -> impl Iterator<Item = &str> {
    keyfile_lines(text)
        .filter(|&(g, _, l)| g == "Environment" && l.split_once('=').is_some_and(|(k, _)| k.trim() == WRAPPER_ENV))
        .map(|(_, _, l)| l)
}

/// Our entry exactly as `flatpak override --env` writes it for a path it need not escape.
fn our_line(p: &Paths) -> String {
    format!("{WRAPPER_ENV}={}", p.flatpak_bin.display())
}

/// Install's look at the override file: `true` if it already sets exactly our entry. Refuses
/// a file it cannot read and any other setting or unsetting of the variable, which
/// `flatpak override --env` would replace and uninstall could not restore.
fn override_set(p: &Paths) -> Result<bool, String> {
    let Some((text, _)) = read_override(p)? else { return Ok(false) };
    let ours = our_line(p);
    if let Some(other) = wrapper_lines(&text).find(|&l| l != ours) {
        return Err(format!("Flatpak Steam's override already has `{other}`; not replacing it."));
    }
    let unsets = keyfile_lines(&text).find(|&(_, _, l)| {
        l.split_once('=').is_some_and(|(k, v)| k.trim() == "unset-environment" && v.split(';').any(|x| x.trim() == WRAPPER_ENV))
    });
    if let Some((_, _, l)) = unsets {
        return Err(format!("Flatpak Steam's override has `{l}`; not changing it. Remove {WRAPPER_ENV} there, then rerun."));
    }
    Ok(wrapper_lines(&text).next().is_some())
}

/// Uninstall's edit of the override file: every line that is exactly our entry, removed byte
/// for byte, and the first other setting of the variable, if any.
fn override_removal(p: &Paths) -> Result<(Option<Action>, Option<String>), String> {
    let Some((text, mode)) = read_override(p)? else { return Ok((None, None)) };
    let ours = our_line(p);
    let other = wrapper_lines(&text).find(|&l| l != ours).map(String::from);
    let after: String = keyfile_lines(&text).filter(|&(g, _, l)| !(g == "Environment" && l == ours)).map(|(_, raw, _)| raw).collect();
    let edit = (after != text).then(|| Action::Edit { path: p.flatpak_override.clone(), before: text, after, mode });
    Ok((edit, other))
}

/// The binaries install placed, by digest. Records written before the Flatpak copy had its
/// own entry cover the native binary only.
#[derive(Debug, Clone, PartialEq)]
struct Record {
    bin: String,
    flatpak: Option<String>,
}

/// The environment.d file install writes: the record, then the hook.
fn conf_text(bin: &Path, r: &Record) -> String {
    let flatpak = r.flatpak.as_ref().map(|d| format!(", flatpak copy {d}")).unwrap_or_default();
    format!("# installed by vulkan-fudger, binary {}{flatpak}\n{WRAPPER_ENV}={}\n", r.bin, bin.display())
}

/// The record in `conf`, if `conf` holds exactly what install writes.
fn installed_record(conf: &[u8], bin: &Path) -> Option<Record> {
    let text = std::str::from_utf8(conf).ok()?;
    let head = text.strip_prefix("# installed by vulkan-fudger, binary ")?.split_once('\n')?.0;
    let r = match head.split_once(", flatpak copy ") {
        Some((bin, flatpak)) => Record { bin: bin.into(), flatpak: Some(flatpak.into()) },
        None => Record { bin: head.into(), flatpak: None },
    };
    (conf_text(bin, &r) == text).then_some(r)
}

/// Refuses a path install would write into the environment.d or override file unless it is
/// UTF-8 and free of characters either format expands or escapes, so the value written is
/// the path itself.
fn plain_path(path: &Path) -> Result<(), String> {
    match path.to_str() {
        Some(s) if !s.chars().any(|c| c.is_control() || matches!(c, '\\' | '$' | '"' | '\'')) => Ok(()),
        _ => Err(format!("{}: unsupported characters in the path; not installing.", path.display())),
    }
}

/// Install's steps. Each binary is recorded right after it is placed, so a run that stops
/// halfway leaves a record of what is on disk.
fn install_actions(p: &Paths, flatpak: bool, exe: &Path) -> Result<Vec<Action>, String> {
    let written = if flatpak { &[&p.bin, &p.flatpak_bin, &p.flatpak_user][..] } else { &[&p.bin] };
    written.iter().try_for_each(|w| plain_path(w))?;
    let digest = file_digest(exe).ok_or(format!("cannot read {}", exe.display()))?;
    let old = match read_regular(&p.conf, 64 << 10) {
        Ok(c) => Some(installed_record(&c, &p.bin).ok_or(format!(
            "{} already exists with other content; not replacing it. Remove it or add `{WRAPPER_ENV}={}` to it yourself, then rerun.",
            p.conf.display(),
            p.bin.display()
        ))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", p.conf.display())),
    };
    // Never take over a wrapper someone else configured.
    let entry_set = flatpak && override_set(p)?;
    let old_flatpak = old.as_ref().and_then(|r| r.flatpak.clone());
    let native = placement(&p.bin, &digest, old.as_ref().map(|r| r.bin.as_str()))?;
    let copy = if flatpak { Some(placement(&p.flatpak_bin, &digest, old_flatpak.as_deref())?) } else { None };
    let mut actions = vec![];
    let mut current = old;
    let mut record = |r: Record, actions: &mut Vec<Action>| {
        if current.as_ref() != Some(&r) {
            actions.push(Action::Write(p.conf.clone(), conf_text(&p.bin, &r), current.is_some()));
            current = Some(r);
        }
    };
    if let Some(replace) = native {
        actions.push(Action::Copy(exe.into(), p.bin.clone(), replace));
    }
    record(Record { bin: digest.clone(), flatpak: old_flatpak }, &mut actions);
    if let Some(copy) = copy {
        if let Some(replace) = copy {
            actions.push(Action::Copy(exe.into(), p.flatpak_bin.clone(), replace));
        }
        record(Record { bin: digest.clone(), flatpak: Some(digest) }, &mut actions);
        if !entry_set {
            actions.push(Action::Run(override_command(p)));
        }
    }
    Ok(actions)
}

/// Uninstall's steps: our Flatpak override entry first, so no hook outlives its binary,
/// then only the binaries install recorded, byte for byte, and the environment.d file only
/// if it holds exactly what install wrote. An override file it cannot read stops it.
fn uninstall_actions(p: &Paths, flatpak: bool) -> Result<Vec<Action>, String> {
    let mut actions = vec![];
    // Only our entry, and every copy of it: `flatpak override --unset-env` would persist an
    // instruction that also hides an inherited value.
    let (edit, other) = if flatpak { override_removal(p)? } else { (None, None) };
    actions.extend(edit);
    let conf = read_regular(&p.conf, 64 << 10);
    let recorded = conf.as_ref().ok().and_then(|c| installed_record(c, &p.bin));
    let mut bins = vec![(&p.bin, recorded.as_ref().map(|r| r.bin.clone()))];
    if flatpak {
        bins.push((&p.flatpak_bin, recorded.as_ref().and_then(|r| r.flatpak.clone())));
    }
    for (bin, digest) in bins {
        if !bin.exists() {
            continue;
        }
        if let Some(line) = other.as_ref().filter(|_| bin == &p.flatpak_bin) {
            println!("leaving {}: Flatpak Steam's override has `{line}`, which uninstall did not write; remove it yourself", bin.display());
        } else if digest.is_some() && file_digest(bin) == digest {
            actions.push(Action::Remove(bin.clone()));
        } else {
            println!("leaving {}: it is not the binary install recorded; remove it yourself", bin.display());
        }
    }
    match (&recorded, &conf) {
        (Some(_), _) => actions.push(Action::Remove(p.conf.clone())),
        (None, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
        (None, _) => {
            println!("leaving {}: it is not what install writes; remove {WRAPPER_ENV} from it yourself", p.conf.display())
        }
    }
    Ok(actions)
}

pub fn run(cmd: &str, args: &[String]) -> Result<(), String> {
    let dry_run = match args {
        [] => false,
        [a] if a == "--dry-run" => true,
        _ => return Err(format!("usage: vulkan-fudger {cmd} [--dry-run]")),
    };
    let p = paths()?;
    let flatpak = flatpak_steam_installed(&p);
    if cmd == "status" {
        return status(&p, flatpak);
    }
    // Uninstall also cleans up after Flatpak Steam itself was removed.
    let flatpak = flatpak
        || (cmd == "uninstall" && [&p.flatpak_bin, &p.flatpak_override].iter().any(|f| f.symlink_metadata().is_ok()));
    check_destinations(&p, flatpak)?;
    let actions = if cmd == "install" {
        install_actions(&p, flatpak, &std::env::current_exe().map_err(|e| e.to_string())?)?
    } else {
        uninstall_actions(&p, flatpak)?
    };
    if actions.is_empty() {
        println!("nothing to {cmd}");
    }
    for a in &actions {
        println!("{}{}", if dry_run { "[dry-run] would " } else { "" }, a.describe());
        if !dry_run {
            a.apply()?;
        }
    }
    if !flatpak {
        println!("Flatpak Steam ({FLATPAK_STEAM}) not installed: no Flatpak changes");
    }
    if !actions.is_empty() {
        println!("Log out and back in (or restart Steam from a shell where {WRAPPER_ENV} is set/unset) for this to take effect.");
    }
    Ok(())
}

fn status(p: &Paths, flatpak: bool) -> Result<(), String> {
    let conf = read_regular(&p.conf, 64 << 10).ok();
    let configured = conf.as_ref().is_some_and(|c| installed_record(c, &p.bin).is_some()) && p.bin.exists();
    println!("hook configured: {}", if configured { "yes" } else { "no" });
    let shown = conf.as_ref().map(|c| String::from_utf8_lossy(c).trim_end().replace('\n', " / "));
    println!("  {}: {}", p.conf.display(), shown.as_deref().unwrap_or("absent"));
    println!("  {}: {}", p.bin.display(), if p.bin.exists() { "present" } else { "absent" });
    match std::env::var(WRAPPER_ENV) {
        Ok(v) if Path::new(&v) == p.bin => println!("active in this environment: yes ({WRAPPER_ENV}={v})"),
        Ok(v) => println!("active in this environment: other wrapper ({WRAPPER_ENV}={v})"),
        Err(_) => println!("active in this environment: no (log out and back in, or restart Steam from a shell with {WRAPPER_ENV} set)"),
    }
    if flatpak {
        match read_override(p) {
            Ok(text) => {
                let lines: Vec<&str> = text.as_ref().map(|(t, _)| wrapper_lines(t).collect()).unwrap_or_default();
                println!("flatpak Steam override: {}", if lines.is_empty() { "none".into() } else { lines.join(" / ") });
            }
            Err(e) => println!("flatpak Steam override: unreadable ({e})"),
        }
    }
    for log in [crate::cache_path()?.join("log"), p.flatpak_log.clone()] {
        if let Some(text) = log_tail(&log) {
            println!("last log lines ({}):", log.display());
            let lines: Vec<&str> = text.lines().collect();
            for l in &lines[lines.len().saturating_sub(5)..] {
                println!("  {l}");
            }
        }
    }
    Ok(())
}

/// The last few KiB of a regular log file.
fn log_tail(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = open_regular(path, std::fs::OpenOptions::new().read(true)).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(8 << 10))).ok()?;
    let mut v = vec![];
    f.take(8 << 10).read_to_end(&mut v).ok()?;
    Some(String::from_utf8_lossy(&v).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vf-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Paths for HOME = `dir`/home and a per-user Flatpak directory inside it.
    fn test_paths(dir: &Path) -> Paths {
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let fp = home.join("fp");
        paths_from(&|v| match v {
            "HOME" => Some(home.clone().into()),
            "FLATPAK_USER_DIR" => Some(fp.clone().into()),
            _ => None,
        })
        .unwrap()
    }

    #[test]
    fn record_round_trip() {
        let bin = Path::new("/h/.local/bin/vulkan-fudger");
        let both = Record { bin: "1-a".into(), flatpak: Some("2-b".into()) };
        assert_eq!(installed_record(conf_text(bin, &both).as_bytes(), bin), Some(both));
        // What earlier versions wrote: the native binary only.
        let old = format!("# installed by vulkan-fudger, binary 1-a\n{WRAPPER_ENV}={}\n", bin.display());
        assert_eq!(installed_record(old.as_bytes(), bin), Some(Record { bin: "1-a".into(), flatpak: None }));
        for other in [format!("{old}OTHER=1\n"), format!("{WRAPPER_ENV}={}\n", bin.display())] {
            assert_eq!(installed_record(other.as_bytes(), bin), None);
        }
    }

    #[test]
    fn binaries_only_replaced_when_recorded() {
        let dir = temp_dir("replace");
        let bin = dir.join("vulkan-fudger");
        let (new, old) = (digest(b"new"), digest(b"old"));
        assert_eq!(placement(&bin, &new, None), Ok(Some(false)), "absent: created");
        std::fs::write(&bin, b"new").unwrap();
        assert!(placement(&bin, &new, None).is_err(), "the same binary, but not recorded");
        assert_eq!(placement(&bin, &new, Some(&old)), Ok(None), "already placed, record not yet updated");
        std::fs::write(&bin, b"old").unwrap();
        assert_eq!(placement(&bin, &new, Some(&old)), Ok(Some(true)), "upgrade of the recorded binary");
        assert!(placement(&bin, &new, None).is_err(), "unrecorded file");
        std::fs::write(&bin, b"user's own").unwrap();
        assert!(placement(&bin, &new, Some(&old)).is_err(), "replaced after install");
        std::fs::remove_file(&bin).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), &bin).unwrap();
        assert!(placement(&bin, &new, None).is_err(), "dangling symlink");
        // A file that appears after the check survives a create.
        std::fs::remove_file(&bin).unwrap();
        let create = Action::Copy(dir.join("src"), bin.clone(), false);
        std::fs::write(dir.join("src"), b"new").unwrap();
        std::fs::write(&bin, b"user's own").unwrap();
        assert!(create.apply().is_err());
        assert_eq!(std::fs::read(&bin).unwrap(), b"user's own");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Applies `actions` except running flatpak.
    fn apply(actions: &[Action]) -> Result<(), String> {
        actions.iter().filter(|a| !matches!(a, Action::Run(_))).try_for_each(Action::apply)
    }

    #[test]
    fn ownership_is_per_destination() {
        let dir = temp_dir("owner");
        let p = test_paths(&dir);
        let (v1, v2) = (dir.join("v1"), dir.join("v2"));
        std::fs::write(&v1, b"v1").unwrap();
        std::fs::write(&v2, b"v2").unwrap();
        let place = |flatpak, exe: &Path| install_actions(&p, flatpak, exe).and_then(|a| apply(&a));
        // Native only: the record does not cover the Flatpak path, so an identical file there
        // is someone else's.
        place(false, &v1).unwrap();
        std::fs::create_dir_all(p.flatpak_bin.parent().unwrap()).unwrap();
        std::fs::copy(&v1, &p.flatpak_bin).unwrap();
        assert!(install_actions(&p, true, &v1).is_err());
        std::fs::remove_file(&p.flatpak_bin).unwrap();
        place(true, &v1).unwrap();
        let rec = |p: &Paths| installed_record(&std::fs::read(&p.conf).unwrap(), &p.bin).unwrap();
        assert_eq!(rec(&p), Record { bin: digest(b"v1"), flatpak: Some(digest(b"v1")) });
        // An upgrade that stops after the native binary: the retry still owns the Flatpak copy.
        let steps = install_actions(&p, true, &v2).unwrap();
        apply(&steps[..2]).unwrap();
        assert_eq!(rec(&p), Record { bin: digest(b"v2"), flatpak: Some(digest(b"v1")) });
        place(true, &v2).unwrap();
        assert_eq!(rec(&p), Record { bin: digest(b"v2"), flatpak: Some(digest(b"v2")) });
        assert_eq!(std::fs::read(&p.flatpak_bin).unwrap(), b"v2");
        // Uninstall removes both binaries and the record.
        apply(&uninstall_actions(&p, true).unwrap()).unwrap();
        assert!(!p.bin.exists() && !p.flatpak_bin.exists() && !p.conf.exists());
        // An identical binary nobody recorded is refused, and the environment.d file only
        // replaced when it is ours.
        std::fs::copy(&v1, &p.bin).unwrap();
        assert!(install_actions(&p, false, &v1).is_err());
        std::fs::remove_file(&p.bin).unwrap();
        std::fs::create_dir_all(p.conf.parent().unwrap()).unwrap();
        std::fs::write(&p.conf, format!("{WRAPPER_ENV}={}\n", p.bin.display())).unwrap();
        assert!(install_actions(&p, false, &v1).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn flatpak_override_only_our_entry() {
        let dir = temp_dir("override");
        let p = test_paths(&dir);
        std::fs::create_dir_all(p.flatpak_override.parent().unwrap()).unwrap();
        let ours = our_line(&p);
        let set = |text: &str| std::fs::write(&p.flatpak_override, text).unwrap();
        let read = || std::fs::read_to_string(&p.flatpak_override).unwrap();
        let removal = || match override_removal(&p).unwrap() {
            (Some(Action::Edit { after, .. }), _) => Some(after),
            (None, _) => None,
            _ => panic!("unexpected action"),
        };
        assert_eq!((override_set(&p), removal()), (Ok(false), None), "no file");
        // As `flatpak override --user --env` writes it next to other settings: only our line goes.
        set(&format!("[Context]\nfilesystems=home;\n\n[Environment]\nOTHER=1\n{ours}\n"));
        assert_eq!(override_set(&p), Ok(true));
        assert_eq!(removal().as_deref(), Some("[Context]\nfilesystems=home;\n\n[Environment]\nOTHER=1\n"));
        // Every copy of it; the rest byte for byte (CRLF, no final newline).
        set(&format!("[Context]\r\nfilesystems=home;\r\n[Environment]\n{ours}\nOTHER=1\n{ours}\nB=2"));
        assert_eq!(removal().as_deref(), Some("[Context]\r\nfilesystems=home;\r\n[Environment]\nOTHER=1\nB=2"));
        // Anything else is not ours: install refuses, uninstall leaves it and reports it. A
        // trailing space is part of a keyfile value, an empty value sets an empty variable.
        for other in ["/other".to_string(), format!("{} ", p.flatpak_bin.display()), String::new()] {
            let line = format!("{WRAPPER_ENV}={other}");
            set(&format!("[Environment]\n{line}\n"));
            assert!(override_set(&p).is_err(), "{line:?}");
            assert_eq!(override_removal(&p).map(|(e, o)| (e.is_none(), o)), Ok((true, Some(line))));
        }
        // Our key outside [Environment] is not an entry.
        set(&format!("[Context]\n{ours}\n"));
        assert_eq!((override_set(&p), removal()), (Ok(false), None));
        // An unset-environment directive for the variable: `--env` would drop it.
        set(&format!("[Context]\nunset-environment=OTHER;{WRAPPER_ENV};\n"));
        assert!(override_set(&p).is_err());
        // An unreadable file is an error, not "no override".
        std::fs::remove_file(&p.flatpak_override).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), &p.flatpak_override).unwrap();
        assert!(override_set(&p).is_err());
        assert!(override_removal(&p).is_err());
        std::fs::remove_file(&p.flatpak_override).unwrap();

        // The edit keeps the file's mode, and changes nothing if the file changed since it was read.
        use std::os::unix::fs::PermissionsExt;
        set(&format!("[Environment]\n{ours}\nOTHER=1"));
        std::fs::set_permissions(&p.flatpak_override, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (edit, _) = override_removal(&p).unwrap();
        edit.unwrap().apply().unwrap();
        assert_eq!(read(), "[Environment]\nOTHER=1");
        assert_eq!(std::fs::metadata(&p.flatpak_override).unwrap().permissions().mode() & 0o777, 0o600);
        set(&format!("[Environment]\n{ours}\n"));
        let (edit, _) = override_removal(&p).unwrap();
        set(&format!("[Environment]\n{ours}\nNEW=1\n"));
        assert!(edit.unwrap().apply().is_err());
        assert_eq!(read(), format!("[Environment]\n{ours}\nNEW=1\n"));
        assert_eq!(std::fs::read_dir(p.flatpak_override.parent().unwrap()).unwrap().count(), 1, "no temporary file left");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn uninstall_removes_the_hook_before_the_binary() {
        let dir = temp_dir("unhook");
        let p = test_paths(&dir);
        let v1 = dir.join("v1");
        std::fs::write(&v1, b"v1").unwrap();
        apply(&install_actions(&p, true, &v1).unwrap()).unwrap();
        std::fs::create_dir_all(p.flatpak_override.parent().unwrap()).unwrap();
        let ours = our_line(&p);
        // Unreadable override: nothing is removed.
        std::os::unix::fs::symlink(dir.join("elsewhere"), &p.flatpak_override).unwrap();
        assert!(uninstall_actions(&p, true).is_err());
        std::fs::remove_file(&p.flatpak_override).unwrap();
        // Duplicated entry: both go, in the first step.
        std::fs::write(&p.flatpak_override, format!("[Environment]\n{ours}\n{ours}\n")).unwrap();
        let steps = uninstall_actions(&p, true).unwrap();
        assert!(matches!(&steps[0], Action::Edit { after, .. } if after == "[Environment]\n"));
        // Another wrapper setting: our Flatpak copy stays, as it may be what that points at.
        std::fs::write(&p.flatpak_override, format!("[Environment]\n{WRAPPER_ENV}=/x\\y\n")).unwrap();
        let steps = uninstall_actions(&p, true).unwrap();
        assert!(steps.iter().all(|a| !matches!(a, Action::Remove(b) if b == &p.flatpak_bin)));
        assert!(steps.iter().any(|a| matches!(a, Action::Remove(b) if b == &p.bin)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn paths_written_into_config_must_be_plain() {
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_dir("plain");
        let exe = dir.join("v1");
        std::fs::write(&exe, b"v1").unwrap();
        // Flatpak writes a backslash as `\\` and environment.d expands `$`; a non-UTF-8 HOME
        // would be written as U+FFFD.
        for name in [&b"ho\\me"[..], b"h$me", b"h\xffme"] {
            let p = test_paths(&dir.join(std::ffi::OsStr::from_bytes(name)));
            assert!(install_actions(&p, false, &exe).is_err(), "{}", p.home.display());
            assert!(install_actions(&p, true, &exe).is_err());
        }
        assert!(install_actions(&test_paths(&dir.join("plain home")), true, &exe).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn flatpak_user_dir_is_the_one_flatpak_uses() {
        let dir = temp_dir("fpdir");
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let with = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, OsString)> =
                [("HOME", home.to_str().unwrap())].iter().chain(vars).map(|(k, v)| (k.to_string(), v.into())).collect();
            paths_from(&|k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
        };
        // Flatpak would resolve these against its working directory: refuse.
        assert!(with(&[("FLATPAK_USER_DIR", "rel")]).is_err());
        assert!(with(&[("XDG_DATA_HOME", "rel")]).is_err());
        // Empty means unset, as for Flatpak.
        assert_eq!(with(&[("FLATPAK_USER_DIR", "")]).unwrap().flatpak_user, home.join(".local/share/flatpak"));
        let p = with(&[("FLATPAK_USER_DIR", "/fp")]).unwrap();
        assert_eq!(p.flatpak_override, Path::new("/fp/overrides").join(FLATPAK_STEAM));
        // flatpak itself is told the same absolute directory.
        assert_eq!(override_command(&p)[..3], ["env", "FLATPAK_USER_DIR=/fp", "flatpak"]);

        // An `overrides` symlink out of HOME is refused, even though the Flatpak directory is inside.
        let p = test_paths(&dir);
        std::fs::create_dir_all(&p.flatpak_user).unwrap();
        std::os::unix::fs::symlink(&dir, p.flatpak_user.join("overrides")).unwrap();
        assert!(check_destinations(&p, false).is_ok());
        assert!(check_destinations(&p, true).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn destinations_must_resolve_inside_home() {
        let dir = temp_dir("home");
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".config")).unwrap();
        std::os::unix::fs::symlink(&dir, home.join("escape")).unwrap();
        assert!(inside_home(&home, &home.join(".local/bin/vulkan-fudger")).is_ok());
        assert!(inside_home(&home, &home.join(".config/environment.d/x.conf")).is_ok());
        assert!(inside_home(&home, &home.join("escape/bin/x")).is_err(), "symlink out of HOME");
        assert!(inside_home(&home, &home.join(".config/../../x")).is_err());
        assert!(inside_home(&home, Path::new("/etc/environment.d/x.conf")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

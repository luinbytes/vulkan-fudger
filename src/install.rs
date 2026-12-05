//! install / uninstall / status of the FOSSILIZE_REPLAY_WRAPPER hook.

use crate::{WRAPPER_ENV, open_regular, read_regular, write_atomic};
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

/// Install replaces `dest` only when it is absent, already the binary being installed
/// (`digest`), or the binary a previous install recorded.
fn may_replace(dest: &Path, digest: &str, recorded: Option<&str>) -> Result<(), String> {
    if dest.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(());
    }
    match file_digest(dest) {
        Some(d) if d == digest || Some(d.as_str()) == recorded => Ok(()),
        _ => Err(format!("{} already exists and is not a binary install recorded; not replacing it. Move it away, then rerun.", dest.display())),
    }
}

enum Action {
    Copy(PathBuf, PathBuf),
    Write(PathBuf, String),
    Remove(PathBuf),
    Run(Vec<String>),
}

impl Action {
    fn describe(&self) -> String {
        match self {
            Action::Copy(from, to) => format!("copy {} -> {}", from.display(), to.display()),
            Action::Write(p, c) => format!("write {}: {}", p.display(), c.trim_end().replace('\n', " / ")),
            Action::Remove(p) => format!("remove {}", p.display()),
            Action::Run(argv) => format!("run {}", argv.join(" ")),
        }
    }

    fn apply(&self) -> Result<(), String> {
        let mkparent = |p: &Path| std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string());
        let res = match self {
            Action::Copy(from, to) => {
                mkparent(to)?;
                let data = std::fs::read(from).map_err(|e| e.to_string())?;
                write_atomic(to, |f| {
                    std::io::Write::write_all(f, &data)?;
                    f.set_permissions(std::fs::Permissions::from_mode(0o755))
                })
            }
            Action::Write(p, c) => {
                mkparent(p)?;
                write_atomic(p, |f| std::io::Write::write_all(f, c.as_bytes()))
            }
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

/// Flatpak Steam's per-user override file, read directly: `flatpak override --show` reports
/// an unreadable file as no override, and Flatpak has no command that removes one variable.
fn read_override(p: &Paths) -> Result<Option<String>, String> {
    match read_regular(&p.flatpak_override, 1 << 20) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        r => r.and_then(|d| String::from_utf8(d).map_err(std::io::Error::other)).map(Some),
    }
    .map_err(|e| format!("{}: {e}", p.flatpak_override.display()))
}

/// The line index and value of the last `FOSSILIZE_REPLAY_WRAPPER` key in the override
/// file's `[Environment]` group.
fn override_entry(text: &str) -> Option<(usize, &str)> {
    let (mut env, mut found) = (false, None);
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.starts_with('[') {
            env = line == "[Environment]";
        } else if let Some((k, v)) = line.split_once('=')
            && env
            && k.trim_end() == WRAPPER_ENV
        {
            found = Some((i, v.trim_start()));
        }
    }
    found
}

/// The wrapper Flatpak Steam's override sets. An empty value only unsets the variable.
fn flatpak_override_value(p: &Paths) -> Result<Option<String>, String> {
    Ok(read_override(p)?.and_then(|t| override_entry(&t).map(|(_, v)| v.to_string())).filter(|v| !v.is_empty()))
}

/// Uninstall's edit of the override file: drop our entry if it still points at our copy.
fn override_removal(p: &Paths) -> Result<Option<Action>, String> {
    let Some(text) = read_override(p)? else { return Ok(None) };
    match override_entry(&text) {
        Some((i, v)) if Path::new(v) == p.flatpak_bin => {
            let rest: String = text.lines().enumerate().filter(|&(j, _)| j != i).map(|(_, l)| format!("{l}\n")).collect();
            Ok(Some(Action::Write(p.flatpak_override.clone(), rest)))
        }
        _ => Ok(None),
    }
}

/// The environment.d file install writes: the installed binary's digest, then the hook.
fn conf_text(bin: &Path, digest: &str) -> String {
    format!("# installed by vulkan-fudger, binary {digest}\n{WRAPPER_ENV}={}\n", bin.display())
}

/// The recorded binary digest, if `conf` holds exactly what install writes.
fn installed_digest(conf: &[u8], bin: &Path) -> Option<String> {
    let text = std::str::from_utf8(conf).ok()?;
    let digest = text.strip_prefix("# installed by vulkan-fudger, binary ")?.split_once('\n')?.0;
    (conf_text(bin, digest) == text).then(|| digest.into())
}

/// What install does with the environment.d file: write it when absent or ours, never
/// replace other content.
fn conf_install(conf: &Path, bin: &Path, digest: &str) -> Result<Option<Action>, String> {
    let text = conf_text(bin, digest);
    match read_regular(conf, 64 << 10) {
        Ok(c) if c == text.as_bytes() => Ok(None),
        Ok(c) if installed_digest(&c, bin).is_some() => Ok(Some(Action::Write(conf.into(), text))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(Action::Write(conf.into(), text))),
        _ => Err(format!(
            "{} already exists with other content; not replacing it. Remove it or add `{WRAPPER_ENV}={}` to it yourself, then rerun.",
            conf.display(),
            bin.display()
        )),
    }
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
    let mut actions = vec![];
    if cmd == "install" {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let digest = file_digest(&exe).ok_or(format!("cannot read {}", exe.display()))?;
        let recorded = read_regular(&p.conf, 64 << 10).ok().and_then(|c| installed_digest(&c, &p.bin));
        if flatpak {
            // Never take over a wrapper someone else configured.
            if let Some(v) = flatpak_override_value(&p)?.filter(|v| Path::new(v) != p.flatpak_bin) {
                return Err(format!("Flatpak Steam already has the override {WRAPPER_ENV}={v}; not replacing it."));
            }
        }
        if std::fs::canonicalize(&p.bin).ok() != Some(exe.clone()) {
            may_replace(&p.bin, &digest, recorded.as_deref())?;
            actions.push(Action::Copy(exe.clone(), p.bin.clone()));
        }
        actions.extend(conf_install(&p.conf, &p.bin, &digest)?);
        if flatpak {
            may_replace(&p.flatpak_bin, &digest, recorded.as_deref())?;
            actions.push(Action::Copy(exe, p.flatpak_bin.clone()));
            actions.push(Action::Run(override_command(&p)));
        }
    } else {
        let conf = read_regular(&p.conf, 64 << 10);
        let recorded = conf.as_ref().ok().and_then(|c| installed_digest(c, &p.bin));
        // Only the binaries install recorded, byte for byte.
        let mut bins = vec![&p.bin];
        if flatpak {
            bins.push(&p.flatpak_bin);
        }
        for bin in bins {
            if !bin.exists() {
                continue;
            }
            if recorded.is_some() && file_digest(bin) == recorded {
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
        // Only remove an override that points at our copy, and only that entry: `flatpak
        // override --unset-env` would persist an instruction that also hides an inherited value.
        if flatpak {
            match override_removal(&p) {
                Ok(a) => actions.extend(a),
                Err(e) => println!("leaving the Flatpak override: {e}"),
            }
        }
    }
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
    let configured = conf.as_ref().is_some_and(|c| installed_digest(c, &p.bin).is_some()) && p.bin.exists();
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
        match flatpak_override_value(p) {
            Ok(Some(v)) => println!("flatpak Steam override: {WRAPPER_ENV}={v}"),
            Ok(None) => println!("flatpak Steam override: none"),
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
    fn conf_only_touched_when_ours() {
        let dir = temp_dir("conf");
        let conf = dir.join("50-vulkan-fudger.conf");
        let bin = Path::new("/h/.local/bin/vulkan-fudger");
        let kind = |a: Result<Option<Action>, String>| match a {
            Ok(None) => "none",
            Ok(Some(Action::Write(..))) => "write",
            Ok(Some(_)) => "other",
            Err(_) => "refuse",
        };
        assert_eq!(kind(conf_install(&conf, bin, "1-a")), "write");
        std::fs::write(&conf, conf_text(bin, "1-a")).unwrap();
        assert_eq!(installed_digest(&std::fs::read(&conf).unwrap(), bin).as_deref(), Some("1-a"));
        assert_eq!(kind(conf_install(&conf, bin, "1-a")), "none");
        assert_eq!(kind(conf_install(&conf, bin, "2-b")), "write", "upgrade replaces our own record");
        for other in [format!("{}OTHER=1\n", conf_text(bin, "1-a")), format!("{WRAPPER_ENV}={}\n", bin.display())] {
            std::fs::write(&conf, &other).unwrap();
            assert_eq!(kind(conf_install(&conf, bin, "1-a")), "refuse");
            assert_eq!(installed_digest(other.as_bytes(), bin), None);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn binaries_only_replaced_when_ours() {
        let dir = temp_dir("replace");
        let bin = dir.join("vulkan-fudger");
        let (new, old) = (digest(b"new"), digest(b"old"));
        assert!(may_replace(&bin, &new, None).is_ok(), "absent");
        std::fs::write(&bin, b"new").unwrap();
        assert!(may_replace(&bin, &new, None).is_ok(), "already the new binary");
        std::fs::write(&bin, b"old").unwrap();
        assert!(may_replace(&bin, &new, Some(&old)).is_ok(), "upgrade of the recorded binary");
        assert!(may_replace(&bin, &new, None).is_err(), "unrecorded file");
        std::fs::write(&bin, b"user's own").unwrap();
        assert!(may_replace(&bin, &new, Some(&old)).is_err(), "replaced after install");
        std::fs::remove_file(&bin).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), &bin).unwrap();
        assert!(may_replace(&bin, &new, None).is_err(), "dangling symlink");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn flatpak_override_only_our_entry() {
        let dir = temp_dir("override");
        let p = test_paths(&dir);
        std::fs::create_dir_all(p.flatpak_override.parent().unwrap()).unwrap();
        let ours = format!("{WRAPPER_ENV}={}", p.flatpak_bin.display());
        let set = |text: &str| std::fs::write(&p.flatpak_override, text).unwrap();
        let removal = || match override_removal(&p).unwrap() {
            Some(Action::Write(path, text)) if path == p.flatpak_override => Some(text),
            None => None,
            _ => panic!("unexpected action"),
        };
        assert_eq!((flatpak_override_value(&p), removal()), (Ok(None), None), "no file");
        // As `flatpak override --user --env` writes it next to other settings: only our line goes.
        set(&format!("[Context]\nfilesystems=home;\n\n[Environment]\nOTHER=1\n{ours}\n"));
        assert_eq!(flatpak_override_value(&p).unwrap().as_deref(), Some(&*p.flatpak_bin.to_string_lossy()));
        assert_eq!(removal().as_deref(), Some("[Context]\nfilesystems=home;\n\n[Environment]\nOTHER=1\n"));
        // Someone else's wrapper, or our key outside [Environment]: left alone.
        set(&format!("[Environment]\n{WRAPPER_ENV}=/other\n"));
        assert_eq!((flatpak_override_value(&p).unwrap().as_deref(), removal()), (Some("/other"), None));
        set(&format!("[Context]\n{ours}\n"));
        assert_eq!((flatpak_override_value(&p), removal()), (Ok(None), None));
        // What `--unset-env` leaves: no wrapper to take over.
        set(&format!("[Environment]\n{WRAPPER_ENV}=\n\n[Context]\nunset-environment={WRAPPER_ENV};\n"));
        assert_eq!((flatpak_override_value(&p), removal()), (Ok(None), None));
        // An unreadable file is an error, not "no override".
        std::fs::remove_file(&p.flatpak_override).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), &p.flatpak_override).unwrap();
        assert!(flatpak_override_value(&p).is_err());
        assert!(override_removal(&p).is_err());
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

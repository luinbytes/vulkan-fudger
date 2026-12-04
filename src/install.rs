//! install / uninstall / status of the FOSSILIZE_REPLAY_WRAPPER hook.

use crate::{WRAPPER_ENV, open_regular, read_regular, write_atomic};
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
}

fn paths() -> Result<Paths, String> {
    let abs = |var| std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute());
    let home = abs("HOME").ok_or("HOME is not an absolute path")?;
    let config = abs("XDG_CONFIG_HOME").unwrap_or(home.join(".config"));
    let app = home.join(".var/app").join(FLATPAK_STEAM);
    Ok(Paths {
        home: home.clone(),
        bin: home.join(".local/bin/vulkan-fudger"),
        conf: config.join("environment.d/50-vulkan-fudger.conf"),
        flatpak_bin: app.join(".local/bin/vulkan-fudger"),
        flatpak_log: app.join("cache/vulkan-fudger/log"),
    })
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
            Action::Write(p, c) => format!("write {}: {}", p.display(), c.trim_end()),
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
fn flatpak_steam_installed(home: &Path) -> bool {
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let user = data.unwrap_or(home.join(".local/share"));
    [Path::new("/var/lib"), &user].iter().any(|d| d.join("flatpak/app").join(FLATPAK_STEAM).is_dir())
}

fn flatpak_override_value() -> Option<String> {
    let out = Command::new("flatpak").args(["override", "--user", "--show", FLATPAK_STEAM]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.lines().find_map(|l| l.trim().strip_prefix(&format!("{WRAPPER_ENV}=")).map(String::from))
}

fn hook_line(bin: &Path) -> String {
    format!("{WRAPPER_ENV}={}\n", bin.display())
}

/// What to do with the environment.d file: install never replaces other content, and
/// uninstall only removes exactly what install writes.
fn conf_action(conf: &Path, line: &str, install: bool) -> Result<Option<Action>, String> {
    let current = read_regular(conf, 64 << 10);
    let ours = current.as_ref().is_ok_and(|c| c == line.as_bytes());
    let absent = matches!(&current, Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    Ok(match (install, ours, absent) {
        (true, true, _) | (false, _, true) => None,
        (true, _, true) => Some(Action::Write(conf.to_path_buf(), line.into())),
        (false, true, _) => Some(Action::Remove(conf.to_path_buf())),
        (true, false, false) => {
            return Err(format!(
                "{} already exists with other content; not replacing it. Remove it or add `{}` to it yourself, then rerun.",
                conf.display(),
                line.trim_end()
            ));
        }
        (false, false, false) => {
            println!("leaving {}: it is not what install writes; remove {WRAPPER_ENV} from it yourself", conf.display());
            None
        }
    })
}

pub fn run(cmd: &str, args: &[String]) -> Result<(), String> {
    let dry_run = match args {
        [] => false,
        [a] if a == "--dry-run" => true,
        _ => return Err(format!("usage: vulkan-fudger {cmd} [--dry-run]")),
    };
    let p = paths()?;
    let flatpak = flatpak_steam_installed(&p.home);
    let mut actions = vec![];
    match cmd {
        "status" => return status(&p, flatpak),
        "install" => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            if std::fs::canonicalize(&p.bin).ok() != Some(exe.clone()) {
                actions.push(Action::Copy(exe.clone(), p.bin.clone()));
            }
            actions.extend(conf_action(&p.conf, &hook_line(&p.bin), true)?);
            if flatpak {
                actions.push(Action::Copy(exe, p.flatpak_bin.clone()));
                actions.push(Action::Run(vec![
                    "flatpak".into(),
                    "override".into(),
                    "--user".into(),
                    format!("--env={WRAPPER_ENV}={}", p.flatpak_bin.display()),
                    FLATPAK_STEAM.into(),
                ]));
            }
        }
        _ => {
            if p.bin.exists() {
                actions.push(Action::Remove(p.bin.clone()));
            }
            actions.extend(conf_action(&p.conf, &hook_line(&p.bin), false)?);
            if flatpak {
                if p.flatpak_bin.exists() {
                    actions.push(Action::Remove(p.flatpak_bin.clone()));
                }
                // Only undo an override that points at our copy.
                if flatpak_override_value().as_deref() == Some(&*p.flatpak_bin.to_string_lossy()) {
                    actions.push(Action::Run(vec![
                        "flatpak".into(),
                        "override".into(),
                        "--user".into(),
                        format!("--unset-env={WRAPPER_ENV}"),
                        FLATPAK_STEAM.into(),
                    ]));
                }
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
    let conf = read_regular(&p.conf, 64 << 10).ok().map(|c| String::from_utf8_lossy(&c).into_owned());
    let configured = conf.as_deref() == Some(hook_line(&p.bin).as_str()) && p.bin.exists();
    println!("hook configured: {}", if configured { "yes" } else { "no" });
    println!("  {}: {}", p.conf.display(), conf.as_deref().map_or("absent", str::trim_end));
    println!("  {}: {}", p.bin.display(), if p.bin.exists() { "present" } else { "absent" });
    match std::env::var(WRAPPER_ENV) {
        Ok(v) if Path::new(&v) == p.bin => println!("active in this environment: yes ({WRAPPER_ENV}={v})"),
        Ok(v) => println!("active in this environment: other wrapper ({WRAPPER_ENV}={v})"),
        Err(_) => println!("active in this environment: no (log out and back in, or restart Steam from a shell with {WRAPPER_ENV} set)"),
    }
    if flatpak {
        match flatpak_override_value() {
            Some(v) => println!("flatpak Steam override: {WRAPPER_ENV}={v}"),
            None => println!("flatpak Steam override: none"),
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

    #[test]
    fn conf_only_touched_when_ours() {
        let dir = std::env::temp_dir().join(format!("vf-test-conf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("50-vulkan-fudger.conf");
        let line = hook_line(Path::new("/h/.local/bin/vulkan-fudger"));
        let kind = |a: Result<Option<Action>, String>| match a {
            Ok(None) => "none",
            Ok(Some(Action::Write(..))) => "write",
            Ok(Some(Action::Remove(..))) => "remove",
            Ok(Some(_)) => "other",
            Err(_) => "refuse",
        };
        assert_eq!(kind(conf_action(&conf, &line, true)), "write");
        assert_eq!(kind(conf_action(&conf, &line, false)), "none");
        std::fs::write(&conf, &line).unwrap();
        assert_eq!(kind(conf_action(&conf, &line, true)), "none");
        assert_eq!(kind(conf_action(&conf, &line, false)), "remove");
        std::fs::write(&conf, format!("{line}OTHER=1\n")).unwrap();
        assert_eq!(kind(conf_action(&conf, &line, true)), "refuse");
        assert_eq!(kind(conf_action(&conf, &line, false)), "none");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

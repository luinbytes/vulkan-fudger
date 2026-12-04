//! install / uninstall / status of the FOSSILIZE_REPLAY_WRAPPER hook.

use crate::{WRAPPER_ENV, write_atomic};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const FLATPAK_STEAM: &str = "com.valvesoftware.Steam";

struct Paths {
    bin: PathBuf,
    conf: PathBuf,
    /// Copy inside the Flatpak Steam app directory, which its sandbox can see at the same path.
    flatpak_bin: PathBuf,
    flatpak_log: PathBuf,
}

fn paths() -> Result<Paths, String> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME not set")?);
    let config = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map_or(home.join(".config"), PathBuf::from);
    let app = home.join(".var/app").join(FLATPAK_STEAM);
    Ok(Paths {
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

fn flatpak_steam_installed() -> bool {
    Command::new("flatpak")
        .args(["info", FLATPAK_STEAM])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn flatpak_override_value() -> Option<String> {
    let out = Command::new("flatpak").args(["override", "--user", "--show", FLATPAK_STEAM]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.lines().find_map(|l| l.trim().strip_prefix(&format!("{WRAPPER_ENV}=")).map(String::from))
}

fn hook_line(bin: &Path) -> String {
    format!("{WRAPPER_ENV}={}\n", bin.display())
}

pub fn run(cmd: &str, args: &[String]) -> Result<(), String> {
    let dry_run = match args {
        [] => false,
        [a] if a == "--dry-run" => true,
        _ => return Err(format!("usage: vulkan-fudger {cmd} [--dry-run]")),
    };
    let p = paths()?;
    let flatpak = flatpak_steam_installed();
    let mut actions = vec![];
    match cmd {
        "status" => return status(&p, flatpak),
        "install" => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            if std::fs::canonicalize(&p.bin).ok() != Some(exe.clone()) {
                actions.push(Action::Copy(exe.clone(), p.bin.clone()));
            }
            actions.push(Action::Write(p.conf.clone(), hook_line(&p.bin)));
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
            for f in [&p.bin, &p.conf] {
                if f.exists() {
                    actions.push(Action::Remove(f.clone()));
                }
            }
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
    let conf = std::fs::read_to_string(&p.conf).ok();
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
    for log in [crate::cache_dir()?.join("log"), p.flatpak_log.clone()] {
        if let Ok(text) = std::fs::read_to_string(&log) {
            println!("last log lines ({}):", log.display());
            let lines: Vec<&str> = text.lines().collect();
            for l in &lines[lines.len().saturating_sub(5)..] {
                println!("  {l}");
            }
        }
    }
    Ok(())
}

//! install / uninstall / status of the FOSSILIZE_REPLAY_WRAPPER hook.

use crate::{WRAPPER_ENV, create_new, open_regular, read_regular, write_atomic};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const FLATPAK_STEAM: &str = "com.valvesoftware.Steam";

struct Paths {
    home: PathBuf,
    bin: PathBuf,
    conf: PathBuf,
    /// Flatpak Steam's app directory, which its sandbox sees at the same path.
    flatpak_app: PathBuf,
}

fn paths() -> Result<Paths, String> {
    let abs = |var| std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute());
    let home = abs("HOME").ok_or("HOME is not an absolute path")?;
    Ok(paths_in(home, abs("XDG_CONFIG_HOME")))
}

fn paths_in(home: PathBuf, config: Option<PathBuf>) -> Paths {
    Paths {
        bin: home.join(".local/bin/vulkan-fudger"),
        conf: config.unwrap_or(home.join(".config")).join("environment.d/50-vulkan-fudger.conf"),
        flatpak_app: home.join(".var/app").join(FLATPAK_STEAM),
        home,
    }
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
/// installed, otherwise `Some` of the content it replaces (`None` to create it). An existing
/// destination is kept or replaced only while it holds exactly the binary `recorded`.
fn placement(dest: &Path, new: &str, recorded: Option<&str>) -> Result<Option<Option<Vec<u8>>>, String> {
    if dest.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(Some(None));
    }
    match (recorded, read_regular(dest, 256 << 20)) {
        (Some(r), Ok(old)) if digest(&old) == r => Ok((r != new).then_some(Some(old))),
        _ => Err(format!("{} already exists and is not a binary install recorded; not replacing it. Move it away, then rerun.", dest.display())),
    }
}

/// `Copy` replaces the destination's content it holds, if any, and `Write` replaces the
/// destination when the flag is set; otherwise both create it, failing if it appeared since
/// it was checked.
enum Action {
    Copy(PathBuf, PathBuf, Option<Vec<u8>>),
    Write(PathBuf, String, bool),
    Remove(PathBuf),
}

impl Action {
    fn describe(&self) -> String {
        match self {
            Action::Copy(from, to, _) => format!("copy {} -> {}", from.display(), to.display()),
            Action::Write(p, c, _) => format!("write {}: {}", p.display(), c.trim_end().replace('\n', " / ")),
            Action::Remove(p) => format!("remove {}", p.display()),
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
                if replace.is_some() { write_atomic(to, fill) } else { create_new(to, fill) }
            }
            Action::Write(p, c, replace) => {
                mkparent(p)?;
                let fill = |f: &mut std::fs::File| std::io::Write::write_all(f, c.as_bytes());
                if *replace { write_atomic(p, fill) } else { create_new(p, fill) }
            }
            Action::Remove(p) => std::fs::remove_file(p),
        };
        res.map_err(|e| format!("{}: {e}", self.describe()))
    }

    /// Puts back what a `Copy` replaced, or removes what it created, while the destination
    /// still holds the copied binary.
    fn undo(&self) {
        let Action::Copy(from, to, old) = self else { return };
        if file_digest(to).is_none() || file_digest(to) != file_digest(from) {
            return;
        }
        let res = match old {
            None => std::fs::remove_file(to),
            Some(old) => write_atomic(to, |f| {
                std::io::Write::write_all(f, old)?;
                f.set_permissions(std::fs::Permissions::from_mode(0o755))
            }),
        };
        if let Err(e) = res {
            println!("could not undo {}: {e}", self.describe());
        }
    }
}

/// Flatpak Steam, seen read-only: its app data under HOME or its installation.
fn flatpak_steam(p: &Paths) -> bool {
    let installs = [Path::new("/var/lib/flatpak"), &p.home.join(".local/share/flatpak")];
    p.flatpak_app.is_dir() || installs.iter().any(|d| d.join("app").join(FLATPAK_STEAM).is_dir())
}

/// A path quoted for the shell commands printed for Flatpak Steam.
fn sh(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

/// What to run by hand for Flatpak Steam, which install and uninstall never change.
fn flatpak_hint(p: &Paths, cmd: &str) -> String {
    let copy = p.flatpak_app.join(".local/bin/vulkan-fudger");
    let mut hint = format!("Flatpak Steam ({FLATPAK_STEAM}) found; {cmd} does not change it.");
    if copy.symlink_metadata().is_ok() {
        hint += &format!(" A file is already at {}. Check it before replacing it.", copy.display());
    }
    if cmd == "install" {
        hint += &format!(
            " Use GNU cp when running these commands to hook it as well.\n  mkdir -p {}\n  cp -nT {} {}\n  flatpak override --user --env={WRAPPER_ENV}={} {FLATPAK_STEAM}\nTo upgrade, check the existing copy and move it away before rerunning the copy command.",
            sh(copy.parent().unwrap()),
            sh(&p.bin),
            sh(&copy),
            sh(&copy)
        );
    } else {
        hint += &format!(
            " If you hooked it, check its overrides with\n  flatpak override --user --show {FLATPAK_STEAM}\n\
             If {WRAPPER_ENV}={} is the only one listed, remove them with\n  flatpak override --user --reset {FLATPAK_STEAM}\n\
             otherwise delete just that line from the {FLATPAK_STEAM} file in ~/.local/share/flatpak/overrides/ \
             (--unset-env would keep an entry that unsets the variable). Then run\n  rm {}",
            copy.display(),
            sh(&copy)
        );
    }
    hint
}

/// The environment.d file install writes: the installed binary's digest, then the hook.
fn conf_text(bin: &Path, digest: &str) -> String {
    format!("# installed by vulkan-fudger, binary {digest}\n{WRAPPER_ENV}={}\n", bin.display())
}

/// The recorded binary digest, if `conf` holds exactly what install writes.
fn installed_digest(conf: &[u8], bin: &Path) -> Option<String> {
    let text = std::str::from_utf8(conf).ok()?;
    let digest = text.strip_prefix("# installed by vulkan-fudger, binary ")?.split_once('\n')?.0;
    let (len, hash) = digest.split_once('-')?;
    let canonical = format!("{}-{:016x}", len.parse::<usize>().ok()?, u64::from_str_radix(hash, 16).ok()?);
    (canonical == digest && conf_text(bin, digest) == text).then(|| digest.into())
}

/// Refuses a path install would write into the environment.d file unless it is UTF-8 and
/// free of characters the format expands or escapes, so the value written is the path itself.
fn plain_path(path: &Path) -> Result<(), String> {
    match path.to_str() {
        Some(s) if !s.chars().any(|c| c.is_control() || matches!(c, '\\' | '$' | '"' | '\'')) => Ok(()),
        _ => Err(format!("{}: unsupported characters in the path; not installing.", path.display())),
    }
}

/// Install's steps: the binary, then its record.
fn install_actions(p: &Paths, exe: &Path) -> Result<Vec<Action>, String> {
    plain_path(&p.bin)?;
    let digest = file_digest(exe).ok_or(format!("cannot read {}", exe.display()))?;
    let old = match read_regular(&p.conf, 64 << 10) {
        Ok(c) => Some(installed_digest(&c, &p.bin).ok_or(format!(
            "{} already exists with other content. Move it away, then rerun install.",
            p.conf.display()
        ))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", p.conf.display())),
    };
    let mut actions = vec![];
    if let Some(replace) = placement(&p.bin, &digest, old.as_deref())? {
        actions.push(Action::Copy(exe.into(), p.bin.clone(), replace));
    }
    if old.as_ref() != Some(&digest) {
        actions.push(Action::Write(p.conf.clone(), conf_text(&p.bin, &digest), old.is_some()));
    }
    Ok(actions)
}

/// Removes a verified environment.d file first, then its matching binary.
fn uninstall_actions(p: &Paths) -> Result<Vec<Action>, String> {
    let recorded = match read_regular(&p.conf, 64 << 10) {
        Ok(c) => Some(installed_digest(&c, &p.bin).ok_or(format!(
            "{} is not exactly what install writes, so it was edited; changing nothing. Remove {WRAPPER_ENV} from it yourself, and {} if you no longer need it.",
            p.conf.display(),
            p.bin.display()
        ))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", p.conf.display())),
    };
    if let Some(recorded) = recorded {
        if file_digest(&p.bin).as_deref() != Some(recorded.as_str()) {
            return Err(format!(
                "The binary at {} is missing or could not be verified against the digest in {}. Remove {WRAPPER_ENV} from that file by hand, and remove the binary by hand if you no longer need it.",
                p.bin.display(),
                p.conf.display()
            ));
        }
        return Ok(vec![Action::Remove(p.conf.clone()), Action::Remove(p.bin.clone())]);
    }
    if p.bin.exists() {
        println!("leaving {}: it is not the binary install recorded; remove it yourself", p.bin.display());
    }
    Ok(vec![])
}

/// Prints `actions` and, unless `dry_run`, applies them in order. A failure undoes the binary
/// copy before it, so a record that could not be written leaves no unrecorded binary.
fn execute(actions: &[Action], dry_run: bool) -> Result<(), String> {
    for (i, a) in actions.iter().enumerate() {
        println!("{}{}", if dry_run { "[dry-run] would " } else { "" }, a.describe());
        if let Err(e) = if dry_run { Ok(()) } else { a.apply() } {
            actions[..i].iter().rev().for_each(Action::undo);
            return Err(e);
        }
    }
    Ok(())
}

pub fn run(cmd: &str, args: &[String]) -> Result<(), String> {
    let dry_run = match args {
        [] => false,
        [a] if a == "--dry-run" => true,
        _ => return Err(format!("usage: vulkan-fudger {cmd} [--dry-run]")),
    };
    let p = paths()?;
    if cmd == "status" {
        return status(&p);
    }
    [&p.bin, &p.conf].into_iter().try_for_each(|t| inside_home(&p.home, t))?;
    let actions = if cmd == "install" {
        install_actions(&p, &std::env::current_exe().map_err(|e| e.to_string())?)?
    } else {
        uninstall_actions(&p)?
    };
    if actions.is_empty() {
        println!("nothing to {cmd}");
    }
    execute(&actions, dry_run)?;
    if !actions.is_empty() {
        if cmd == "uninstall" {
            println!("After uninstall, {WRAPPER_ENV} stays set in the current login session until the next login. Fossilize falls back to stock replay in the meantime.");
        } else {
            println!("Log out and back in (or restart Steam from a shell where {WRAPPER_ENV} is set) for this to take effect.");
        }
    }
    if flatpak_steam(&p) {
        println!("{}", flatpak_hint(&p, cmd));
    }
    Ok(())
}

fn status(p: &Paths) -> Result<(), String> {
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
    for log in [crate::cache_path()?.join("log"), p.flatpak_app.join("cache/vulkan-fudger/log")] {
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

    /// Paths for HOME = `dir`/home.
    fn test_paths(dir: &Path) -> Paths {
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        paths_in(home, None)
    }

    fn apply(actions: &[Action]) -> Result<(), String> {
        actions.iter().try_for_each(Action::apply)
    }

    #[test]
    fn record_round_trip() {
        let bin = Path::new("/h/.local/bin/vulkan-fudger");
        let d = digest(b"v1");
        assert_eq!(installed_digest(conf_text(bin, &d).as_bytes(), bin), Some(d.clone()));
        // Anything else on the record line was added by someone else.
        for edited in [format!("{d} keep me"), d.to_uppercase(), format!("0{d}"), String::new()] {
            assert_eq!(installed_digest(conf_text(bin, &edited).as_bytes(), bin), None, "{edited:?}");
        }
        let old = format!("# installed by vulkan-fudger, binary 1-a\n{WRAPPER_ENV}={}\n", bin.display());
        for other in [format!("{old}OTHER=1\n"), format!("{WRAPPER_ENV}={}\n", bin.display())] {
            assert_eq!(installed_digest(other.as_bytes(), bin), None);
        }
    }

    #[test]
    fn uninstall_refuses_an_unverified_pair() {
        let dir = temp_dir("unverified");
        let p = test_paths(&dir);
        let exe = dir.join("v1");
        std::fs::write(&exe, b"v1").unwrap();
        apply(&install_actions(&p, &exe).unwrap()).unwrap();
        let original = digest(b"v1");
        let last = if original.ends_with('0') { '1' } else { '0' };
        let edited = conf_text(&p.bin, &format!("{}{last}", &original[..original.len() - 1]));
        std::fs::write(&p.conf, &edited).unwrap();
        let uninstall = || uninstall_actions(&p).and_then(|actions| apply(&actions));
        assert!(uninstall().is_err(), "uninstall accepted a one-digit digest edit");
        assert_eq!(std::fs::read_to_string(&p.conf).unwrap(), edited);
        assert_eq!(std::fs::read(&p.bin).unwrap(), b"v1");

        let conf = conf_text(&p.bin, &original);
        std::fs::write(&p.conf, &conf).unwrap();
        std::fs::remove_file(&p.bin).unwrap();
        assert!(uninstall().is_err(), "uninstall accepted a missing binary");
        assert_eq!(std::fs::read_to_string(&p.conf).unwrap(), conf);
        assert!(!p.bin.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn binaries_only_replaced_when_recorded() {
        let dir = temp_dir("replace");
        let bin = dir.join("vulkan-fudger");
        let (new, old) = (digest(b"new"), digest(b"old"));
        assert_eq!(placement(&bin, &new, None), Ok(Some(None)), "absent: created");
        std::fs::write(&bin, b"new").unwrap();
        assert!(placement(&bin, &new, None).is_err(), "the same binary, but not recorded");
        assert!(placement(&bin, &new, Some(&old)).is_err(), "the new binary, put there by someone else");
        assert_eq!(placement(&bin, &new, Some(&new)), Ok(None), "already installed");
        std::fs::write(&bin, b"old").unwrap();
        assert_eq!(placement(&bin, &new, Some(&old)), Ok(Some(Some(b"old".to_vec()))), "upgrade of the recorded binary");
        assert!(placement(&bin, &new, None).is_err(), "unrecorded file");
        std::fs::write(&bin, b"user's own").unwrap();
        assert!(placement(&bin, &new, Some(&old)).is_err(), "replaced after install");
        std::fs::remove_file(&bin).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), &bin).unwrap();
        assert!(placement(&bin, &new, None).is_err(), "dangling symlink");
        // A file that appears after the check survives a create.
        std::fs::remove_file(&bin).unwrap();
        let create = Action::Copy(dir.join("src"), bin.clone(), None);
        std::fs::write(dir.join("src"), b"new").unwrap();
        std::fs::write(&bin, b"user's own").unwrap();
        assert!(create.apply().is_err());
        assert_eq!(std::fs::read(&bin).unwrap(), b"user's own");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn install_upgrade_uninstall() {
        let dir = temp_dir("owner");
        let p = test_paths(&dir);
        let (v1, v2) = (dir.join("v1"), dir.join("v2"));
        std::fs::write(&v1, b"v1").unwrap();
        std::fs::write(&v2, b"v2").unwrap();
        apply(&install_actions(&p, &v1).unwrap()).unwrap();
        apply(&install_actions(&p, &v2).unwrap()).unwrap();
        assert_eq!(installed_digest(&std::fs::read(&p.conf).unwrap(), &p.bin), Some(digest(b"v2")));
        assert!(install_actions(&p, &v2).unwrap().is_empty());
        apply(&uninstall_actions(&p).unwrap()).unwrap();
        assert!(!p.bin.exists() && !p.conf.exists());
        // An identical binary nobody recorded is refused, and the environment.d file only
        // replaced when it is ours.
        std::fs::copy(&v1, &p.bin).unwrap();
        assert!(install_actions(&p, &v1).is_err());
        std::fs::remove_file(&p.bin).unwrap();
        std::fs::write(&p.conf, format!("{WRAPPER_ENV}={}\n", p.bin.display())).unwrap();
        assert!(install_actions(&p, &v1).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_record_rolls_back_the_binary() {
        let dir = temp_dir("rollback");
        let p = test_paths(&dir);
        let (v1, v2) = (dir.join("v1"), dir.join("v2"));
        std::fs::write(&v1, b"v1").unwrap();
        std::fs::write(&v2, b"v2").unwrap();
        let envd = p.conf.parent().unwrap();
        std::fs::create_dir_all(envd).unwrap();
        let writable = |w| std::fs::set_permissions(envd, std::fs::Permissions::from_mode(if w { 0o755 } else { 0o555 })).unwrap();
        // The record cannot be written: the created binary goes again and a retry works.
        writable(false);
        assert!(execute(&install_actions(&p, &v1).unwrap(), false).is_err());
        assert!(!p.bin.exists());
        writable(true);
        execute(&install_actions(&p, &v1).unwrap(), false).unwrap();
        // The same on upgrade: the replaced binary comes back.
        writable(false);
        assert!(execute(&install_actions(&p, &v2).unwrap(), false).is_err());
        assert_eq!(std::fs::read(&p.bin).unwrap(), b"v1");
        writable(true);
        execute(&install_actions(&p, &v2).unwrap(), false).unwrap();
        assert_eq!(std::fs::read(&p.bin).unwrap(), b"v2");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn uninstall_removes_the_hook_before_the_binary() {
        let dir = temp_dir("unhook");
        let p = test_paths(&dir);
        let v1 = dir.join("v1");
        std::fs::write(&v1, b"v1").unwrap();
        execute(&install_actions(&p, &v1).unwrap(), false).unwrap();
        let envd = p.conf.parent().unwrap();
        std::fs::set_permissions(envd, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(execute(&uninstall_actions(&p).unwrap(), false).is_err());
        std::fs::set_permissions(envd, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(p.conf.exists() && p.bin.exists(), "the hook still has its binary");
        // An edited record: nothing is removed.
        let conf = std::fs::read_to_string(&p.conf).unwrap();
        std::fs::write(&p.conf, conf.replacen('\n', " keep me\n", 1)).unwrap();
        assert!(uninstall_actions(&p).is_err());
        std::fs::write(&p.conf, conf).unwrap();
        execute(&uninstall_actions(&p).unwrap(), false).unwrap();
        assert!(!p.conf.exists() && !p.bin.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn flatpak_steam_is_only_described() {
        let dir = temp_dir("flatpak");
        let p = test_paths(&dir);
        std::fs::create_dir_all(&p.flatpak_app).unwrap();
        assert!(flatpak_steam(&p));
        let copy = p.flatpak_app.join(".local/bin/vulkan-fudger");
        let hint = flatpak_hint(&p, "install");
        assert!(hint.contains(&format!("--env={WRAPPER_ENV}={} {FLATPAK_STEAM}", sh(&copy))), "{hint}");
        assert!(hint.contains(&format!("\n  cp -nT {} {}\n", sh(&p.bin), sh(&copy))), "{hint}");
        assert!(flatpak_hint(&p, "uninstall").contains(&format!("rm {}", sh(&copy))));
        assert_eq!(sh(Path::new("/a b/it's")), r"'/a b/it'\''s'");
        // Neither plan touches the app directory.
        let exe = dir.join("v1");
        std::fs::write(&exe, b"v1").unwrap();
        apply(&install_actions(&p, &exe).unwrap()).unwrap();
        apply(&uninstall_actions(&p).unwrap()).unwrap();
        assert_eq!(std::fs::read_dir(&p.flatpak_app).unwrap().count(), 0);
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&exe, &copy).unwrap();
        let hint = flatpak_hint(&p, "install");
        assert!(hint.contains(&format!("A file is already at {}. Check it before replacing it.", copy.display())), "{hint}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn paths_written_into_config_must_be_plain() {
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_dir("plain");
        let exe = dir.join("v1");
        std::fs::write(&exe, b"v1").unwrap();
        // environment.d expands `$`; a non-UTF-8 HOME would be written as U+FFFD.
        for name in [&b"ho\\me"[..], b"h$me", b"h\xffme"] {
            let p = test_paths(&dir.join(std::ffi::OsStr::from_bytes(name)));
            assert!(install_actions(&p, &exe).is_err(), "{}", p.home.display());
        }
        assert!(install_actions(&test_paths(&dir.join("plain home")), &exe).is_ok());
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

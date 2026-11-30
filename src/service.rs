//! The OS-specific parts of setting aulë up: creating a job user, and
//! running aulë as a system service (systemd on Linux, launchd on macOS).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Whether aulë's system service is installed and running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    NotInstalled,
    Inactive,
    Active,
}

/// The command that restarts aulë, for messages.
#[cfg(target_os = "macos")]
pub const RESTART_COMMAND: &str = "sudo launchctl kill TERM system/io.github.reka18.aule";
#[cfg(not(target_os = "macos"))]
pub const RESTART_COMMAND: &str = "sudo systemctl restart aule";
/// What to run by hand so the service picks up a changed definition.
#[cfg(target_os = "macos")]
pub const RELOAD_COMMAND: &str = "sudo launchctl bootout system/io.github.reka18.aule; \
     while sudo launchctl print system/io.github.reka18.aule >/dev/null 2>&1; do sleep 2; done; \
     sudo launchctl enable system/io.github.reka18.aule; \
     sudo launchctl bootstrap system /Library/LaunchDaemons/io.github.reka18.aule.plist";
#[cfg(not(target_os = "macos"))]
pub const RELOAD_COMMAND: &str = "sudo systemctl restart aule";

/// The command that starts aulë now and at every boot, for messages.
#[cfg(target_os = "macos")]
pub const ENABLE_COMMAND: &str =
    "sudo launchctl bootstrap system /Library/LaunchDaemons/io.github.reka18.aule.plist";
#[cfg(not(target_os = "macos"))]
pub const ENABLE_COMMAND: &str = "sudo systemctl enable --now aule";

/// Where a new job user's home directory goes.
#[must_use]
pub fn home_for(name: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("/Users/{name}")
    } else {
        format!("/home/{name}")
    }
}

/// Creates `name` as a locked account (no password, no login) with its own
/// group and a home only it and its group can read.
pub fn create_user(name: &str) -> std::io::Result<()> {
    let home = home_for(name);
    create_account(name, &home)?;
    run("chmod", &["750", &home])
}

#[cfg(not(target_os = "macos"))]
fn create_account(name: &str, home: &str) -> std::io::Result<()> {
    run(
        "useradd",
        &[
            "--create-home",
            "--home-dir",
            home,
            "--shell",
            "/bin/bash",
            "--user-group",
            name,
        ],
    )?;
    run("passwd", &["-l", name])
}

/// macOS has no useradd: the account is written to the local directory
/// with dscl, hidden from the login window, and given `*` as its password,
/// which matches nothing, so nobody can log in as it.
#[cfg(target_os = "macos")]
fn create_account(name: &str, home: &str) -> std::io::Result<()> {
    let id = free_id(600).ok_or_else(|| std::io::Error::other("no free uid/gid from 600 up"))?;
    let id = id.to_string();
    run(
        "dseditgroup",
        &["-o", "create", "-r", "aulë job user", "-i", &id, name],
    )?;
    let record = format!("/Users/{name}");
    run("dscl", &[".", "-create", &record])?;
    for (key, value) in [
        ("RealName", "aulë job user"),
        ("UniqueID", id.as_str()),
        ("PrimaryGroupID", id.as_str()),
        ("NFSHomeDirectory", home),
        ("UserShell", "/bin/zsh"),
        ("Password", "*"),
        ("IsHidden", "1"),
    ] {
        run("dscl", &[".", "-create", &record, key, value])?;
    }
    run("mkdir", &["-p", home])?;
    run("chown", &[&format!("{name}:{name}"), home])
}

/// The first id from `start` that is neither a uid nor a gid, so the new
/// user and its group can share it.
#[cfg(target_os = "macos")]
fn free_id(start: u32) -> Option<u32> {
    use nix::unistd::{Gid, Group, Uid, User};
    (start..start + 10_000).find(|&id| {
        matches!(User::from_uid(Uid::from_raw(id)), Ok(None))
            && matches!(Group::from_gid(Gid::from_raw(id)), Ok(None))
    })
}

/// Whether jobs could use Docker through a `docker` group. Docker Desktop on
/// macOS doesn't work that way, so the question isn't asked there.
#[must_use]
pub fn docker_group_access() -> bool {
    cfg!(not(target_os = "macos")) && Path::new("/var/run/docker.sock").exists()
}

#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn state() -> State {
    if !succeeds("systemctl", &["cat", "aule.service"]) {
        return State::NotInstalled;
    }
    if succeeds("systemctl", &["is-active", "--quiet", "aule"]) {
        State::Active
    } else {
        State::Inactive
    }
}

/// Enables and starts aulë, or restarts it (draining running jobs first).
#[cfg(not(target_os = "macos"))]
pub fn start(restart: bool) -> std::io::Result<()> {
    if restart {
        run("systemctl", &["restart", "aule"])
    } else {
        run("systemctl", &["enable", "--now", "aule"])
    }
}

#[cfg(target_os = "macos")]
const LABEL: &str = "io.github.reka18.aule";
#[cfg(target_os = "macos")]
const PLIST: &str = "/Library/LaunchDaemons/io.github.reka18.aule.plist";

#[cfg(target_os = "macos")]
#[must_use]
pub fn state() -> State {
    if !Path::new(PLIST).exists() {
        return State::NotInstalled;
    }
    let printed = Command::new("launchctl")
        .args(["print", &format!("system/{LABEL}")])
        .stderr(Stdio::null())
        .output();
    match printed {
        Ok(o)
            if o.status.success()
                && String::from_utf8_lossy(&o.stdout).contains("state = running") =>
        {
            State::Active
        }
        _ => State::Inactive,
    }
}

/// Loads and starts aulë (and at every boot), or restarts it.
///
/// A restart sends SIGTERM: aulë drains (running jobs finish), exits, and
/// launchd starts it again because the plist sets `KeepAlive`.
#[cfg(target_os = "macos")]
pub fn start(restart: bool) -> std::io::Result<()> {
    let target = format!("system/{LABEL}");
    if restart {
        return run("launchctl", &["kill", "TERM", &target]);
    }
    run("launchctl", &["enable", &target])?;
    if succeeds("launchctl", &["print", &target]) {
        // Loaded but not running: start it.
        run("launchctl", &["kickstart", &target])
    } else {
        run("launchctl", &["bootstrap", "system", PLIST])
    }
}

/// Whether the running service was started before `bin` was last written,
/// so it still runs what was there before. `false` when that can't be told.
#[must_use]
pub fn started_before(bin: &Path) -> bool {
    let age = |t: std::time::SystemTime| t.elapsed().ok().map(|d| d.as_secs());
    let Some(written) = std::fs::metadata(bin)
        .and_then(|m| m.modified())
        .ok()
        .and_then(age)
    else {
        return false;
    };
    let Some(pid) = main_pid() else {
        return false;
    };
    let etime = Command::new("ps")
        .args(["-o", "etime=", "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output();
    let Some(running) = etime
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_etime(&String::from_utf8_lossy(&o.stdout)))
    else {
        return false;
    };
    running > written
}

/// The service's main process.
#[cfg(not(target_os = "macos"))]
fn main_pid() -> Option<u32> {
    let out = Command::new("systemctl")
        .args(["show", "--property=MainPID", "--value", "aule.service"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (pid != 0).then_some(pid)
}

#[cfg(target_os = "macos")]
fn main_pid() -> Option<u32> {
    let out = Command::new("launchctl")
        .args(["print", &format!("system/{LABEL}")])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.trim().strip_prefix("pid = ")?.trim().parse().ok())
}

/// Seconds from `ps -o etime`: `[[dd-]hh:]mm:ss`.
#[must_use]
pub fn parse_etime(s: &str) -> Option<u64> {
    let s = s.trim();
    let (days, rest) = match s.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().ok()?, rest),
        None => (0, s),
    };
    let parts: Vec<u64> = rest
        .split(':')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let hms = match parts[..] {
        [m, s] => m * 60 + s,
        [h, m, s] => h * 3600 + m * 60 + s,
        _ => return None,
    };
    Some(days * 86400 + hms)
}

/// The systemd unit and launchd plist that ship in `packaging/`, as
/// `packaging/install.sh` installs them: for `/usr/local/bin/aule`.
pub const SYSTEMD_UNIT: &str = include_str!("../packaging/systemd/aule.service");
pub const LAUNCHD_PLIST: &str = include_str!("../packaging/launchd/io.github.reka18.aule.plist");
const TEMPLATE_BINARY: &str = "/usr/local/bin/aule";

/// Where `aule init` writes the service definition.
#[cfg(target_os = "macos")]
pub const DEFINITION: &str = PLIST;
#[cfg(not(target_os = "macos"))]
pub const DEFINITION: &str = "/etc/systemd/system/aule.service";

/// How to find the installed service's definition, for messages. systemd
/// may have loaded it from another folder than `DEFINITION` (the .deb's is
/// in /lib/systemd/system).
#[cfg(target_os = "macos")]
pub const DEFINITION_HINT: &str = PLIST;
#[cfg(not(target_os = "macos"))]
pub const DEFINITION_HINT: &str = "`systemctl cat aule` shows where it is";

/// The path the service should run aulë from: this binary's, except that a
/// Homebrew install's versioned Cellar path becomes Homebrew's `opt` link
/// for it, which follows upgrades.
pub fn service_binary() -> std::io::Result<PathBuf> {
    Ok(stable_path(&std::env::current_exe()?))
}

/// The binary the installed service runs, from its definition. `Ok(None)`
/// when the service isn't installed.
#[cfg(not(target_os = "macos"))]
pub fn installed_binary() -> Result<Option<PathBuf>, String> {
    // What systemd has loaded, whichever folder the unit is in (the .deb
    // puts it in /lib/systemd/system) and with any drop-ins applied.
    let out = Command::new("systemctl")
        .args([
            "show",
            "--property=LoadState",
            "--property=ExecStart",
            "aule.service",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("systemctl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "systemctl show aule.service failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    exec_start_path(&String::from_utf8_lossy(&out.stdout))
}

/// The binary in `systemctl show --property=LoadState --property=ExecStart`
/// output. `Ok(None)` when no such unit is loaded.
pub fn exec_start_path(show: &str) -> Result<Option<PathBuf>, String> {
    let value = |key: &str| {
        show.lines()
            .find_map(|l| l.strip_prefix(key).and_then(|l| l.strip_prefix('=')))
    };
    if value("LoadState") == Some("not-found") {
        return Ok(None);
    }
    // ExecStart={ path=/usr/local/bin/aule ; argv[]=/usr/local/bin/aule run … }
    let path = value("ExecStart")
        .and_then(|v| v.strip_prefix("{ path="))
        .and_then(|v| v.split_once(" ; argv[]=").map(|(path, _)| path))
        .filter(|p| !p.is_empty())
        .ok_or("the unit has no ExecStart that systemctl can show")?;
    Ok(Some(PathBuf::from(path)))
}

/// The binary the installed service runs, from its definition. `Ok(None)`
/// when the service isn't installed.
#[cfg(target_os = "macos")]
pub fn installed_binary() -> Result<Option<PathBuf>, String> {
    if !Path::new(PLIST).exists() {
        return Ok(None);
    }
    // plutil reads XML and binary plists alike. `Program` wins over
    // `ProgramArguments` in launchd when both are set.
    for key in ["Program", "ProgramArguments.0"] {
        let out = Command::new("/usr/bin/plutil")
            .args(["-extract", key, "raw", "-o", "-", PLIST])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("plutil: {e}"))?;
        let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if out.status.success() && !path.is_empty() {
            return Ok(Some(PathBuf::from(path)));
        }
    }
    Err(format!("{PLIST} names no program that plutil can read"))
}

/// `<prefix>/Cellar/aule/<version>/bin/aule` → `<prefix>/opt/aule/bin/aule`;
/// any other path as it is.
#[must_use]
pub fn stable_path(exe: &Path) -> PathBuf {
    let s = exe.to_string_lossy();
    if let Some(i) = s.find("/Cellar/aule/") {
        let rest = &s[i + "/Cellar/aule/".len()..];
        if let Some(j) = rest.find('/').filter(|&j| j > 0) {
            return PathBuf::from(format!("{}/opt/aule{}", &s[..i], &rest[j..]));
        }
    }
    exe.to_path_buf()
}

/// `template` (`SYSTEMD_UNIT` or `LAUNCHD_PLIST`) for the binary at `exe`.
/// Only plain absolute paths are taken (letters, digits, `/._+-@`), so
/// nothing in them needs quoting in a unit file or escaping in XML.
pub fn render(template: &str, exe: &Path) -> std::io::Result<String> {
    Ok(template.replace(TEMPLATE_BINARY, plain_path(exe)?))
}

/// `exe` as text, if it is a plain absolute path.
fn plain_path(exe: &Path) -> std::io::Result<&str> {
    let p = exe.to_str().unwrap_or_default();
    let plain = p.starts_with('/')
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._+-@".contains(c));
    if !plain {
        return Err(std::io::Error::other(format!(
            "aulë's path {} has characters a service definition would need quoted; \
             install aulë somewhere plainer, such as /usr/local/bin",
            exe.display()
        )));
    }
    Ok(p)
}

/// `text` (a systemd unit or a launchd plist) with the program `from`
/// replaced by `to`: on `ExecStart=` lines and in `<string>` elements,
/// where it is the whole program path. Everything else, such as the
/// admin's own settings, stays. `None` if `from` isn't there to replace.
#[must_use]
pub fn repoint_text(text: &str, from: &str, to: &str) -> Option<String> {
    let element = format!("<string>{from}</string>");
    let mut found = false;
    let lines: Vec<String> = text
        .split_inclusive('\n')
        .map(|line| {
            if let Some((head, rest)) = exec_start_program(line)
                .and_then(|(head, program)| Some((head, program.strip_prefix(from)?)))
                .filter(|(_, rest)| rest.starts_with([' ', '\t', '\n', '\r']) || rest.is_empty())
            {
                found = true;
                format!("{head}{to}{rest}")
            } else if line.contains(&element) {
                found = true;
                line.replace(&element, &format!("<string>{to}</string>"))
            } else {
                line.to_owned()
            }
        })
        .collect();
    found.then(|| lines.concat())
}

/// Splits an `ExecStart` line of a unit into everything up to the program
/// (the key, `=`, spaces and systemd's prefixes such as `-` and `@`) and
/// the rest, which starts with the program.
fn exec_start_program(line: &str) -> Option<(&str, &str)> {
    let value = line
        .strip_prefix("ExecStart")?
        .trim_start_matches([' ', '\t'])
        .strip_prefix('=')?
        .trim_start_matches([' ', '\t'])
        .trim_start_matches(['-', '@', ':', '+', '!']);
    Some(line.split_at(line.len() - value.len()))
}

/// The new text of a definition that should run `to` in place of `from`:
/// `old` edited where it names `from`, or `template` rendered for `to`
/// when there is no definition file yet (the service was loaded from
/// elsewhere, like the .deb's unit). A file that is there but doesn't name
/// `from` the way [`repoint_text`] reads it is the admin's own: an error,
/// not a replacement.
fn repointed(old: Option<&str>, from: &Path, to: &Path, template: &str) -> std::io::Result<String> {
    let to_text = plain_path(to)?;
    let Some(old) = old else {
        return render(template, to);
    };
    repoint_text(old, &from.to_string_lossy(), to_text).ok_or_else(|| {
        std::io::Error::other(format!(
            "{DEFINITION} doesn't name {} in a way aule init can edit, so nothing was changed; \
             put {to_text} there by hand",
            from.display()
        ))
    })
}

/// Points the installed service at `to` in place of `from`. The definition
/// at [`DEFINITION`] is edited where it names `from`; if there is no file
/// there (the service was loaded from elsewhere, like the .deb's unit), a
/// fresh one for `to` is written. The old file is first copied into
/// `backup_dir`, and that copy's path returned. Neither file gets wider
/// permissions than the old one had. The running service isn't touched:
/// [`reload`] does that.
pub fn repoint(from: &Path, to: &Path, backup_dir: &Path) -> std::io::Result<Option<PathBuf>> {
    use std::os::unix::fs::PermissionsExt;
    #[cfg(target_os = "macos")]
    let template = LAUNCHD_PLIST;
    #[cfg(not(target_os = "macos"))]
    let template = SYSTEMD_UNIT;
    let definition = Path::new(DEFINITION);
    let (old, mode) = match std::fs::read_to_string(definition) {
        Ok(t) => {
            let mode = std::fs::metadata(definition)?.permissions().mode();
            (Some(t), mode & 0o644)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, 0o644),
        Err(e) => return Err(e),
    };
    let new = repointed(old.as_deref(), from, to, template)?;
    let backup = match &old {
        Some(old) => {
            let name = definition.file_name().unwrap_or_default().to_string_lossy();
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            std::fs::create_dir_all(backup_dir)?;
            let backup = backup_dir.join(format!("{name}.bak-{secs}"));
            write_root_file(&backup, old, mode)?;
            Some(backup)
        }
        None => None,
    };
    write_root_file(definition, &new, mode)?;
    #[cfg(not(target_os = "macos"))]
    {
        run("systemctl", &["daemon-reload"])?;
        // A drop-in can set ExecStart over the file's.
        if installed_binary() != Ok(Some(to.to_path_buf())) {
            return Err(std::io::Error::other(format!(
                "{DEFINITION} now names {}, but systemd still starts something else: a \
                 drop-in may set ExecStart ({DEFINITION_HINT})",
                to.display()
            )));
        }
    }
    Ok(backup)
}

/// Whether the service manager holds an older definition than the file:
/// launchd keeps what it loaded until the job is booted out, so a
/// definition changed without a [`reload`] isn't in use yet.
#[cfg(target_os = "macos")]
#[must_use]
pub fn definition_not_loaded() -> bool {
    let Ok(Some(bin)) = installed_binary() else {
        return false;
    };
    let printed = Command::new("launchctl")
        .args(["print", &format!("system/{LABEL}")])
        .stderr(Stdio::null())
        .output();
    let Ok(out) = printed else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("program = ")
                .map(str::trim)
                .map(PathBuf::from)
        })
        .is_some_and(|loaded| loaded != bin)
}

/// systemd reads the unit again at `daemon-reload`, which every change
/// here runs, and a restart then uses it.
#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn definition_not_loaded() -> bool {
    false
}

/// Starts the service on a definition that was just changed. `active`:
/// it is running now. Running jobs finish first, and this waits for them.
#[cfg(not(target_os = "macos"))]
pub fn reload(active: bool) -> std::io::Result<()> {
    // `repoint` and `install` already ran daemon-reload.
    start(active)
}

/// launchd keeps the definition it loaded, so the job is booted out (aulë
/// drains and exits) and bootstrapped again from the file.
#[cfg(target_os = "macos")]
pub fn reload(_active: bool) -> std::io::Result<()> {
    let target = format!("system/{LABEL}");
    if succeeds("launchctl", &["print", &target]) {
        // bootout can return before aulë has finished draining, with an
        // "in progress" error: whether it is gone is checked below.
        let _ = Command::new("launchctl")
            .args(["bootout", &target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        while succeeds("launchctl", &["print", &target]) {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }
    run("launchctl", &["enable", &target])?;
    run("launchctl", &["bootstrap", "system", PLIST])
}

/// Why someone other than root could change what the service runs as
/// root: the binary, a link on the way to it, or a folder above either,
/// owned by another user or writable by group or others. `None` when only
/// root can. Links are followed one hop at a time, so a link in the middle
/// of the path is checked along with the folders above it and above what
/// it points to. Anything that can't be checked counts as changeable.
#[must_use]
pub fn not_root_only(exe: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    not_root_only_in(exe, |p| {
        let m = std::fs::symlink_metadata(p)?;
        let target = if m.file_type().is_symlink() {
            Some(std::fs::read_link(p)?)
        } else {
            None
        };
        Ok((m.uid(), m.mode(), target))
    })
}

/// `not_root_only` over `lstat`, which gives a path's owner, its mode and,
/// for a link, where it points, without following it.
fn not_root_only_in(
    exe: &Path,
    lstat: impl Fn(&Path) -> std::io::Result<(u32, u32, Option<PathBuf>)>,
) -> Option<String> {
    const MAX_PATHS: usize = 400;
    if !exe.is_absolute() {
        return Some(format!("{} isn't an absolute path", exe.display()));
    }
    let mut todo = vec![exe.to_path_buf()];
    let mut seen = std::collections::HashSet::new();
    while let Some(path) = todo.pop() {
        for p in path.ancestors() {
            if !seen.insert(p.to_path_buf()) {
                continue;
            }
            if seen.len() > MAX_PATHS {
                return Some(format!("{} goes through too many links", exe.display()));
            }
            let (uid, mode, target) = match lstat(p) {
                Ok(found) => found,
                Err(e) => return Some(format!("{} can't be checked ({e})", p.display())),
            };
            if uid != 0 {
                let owner = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
                    .ok()
                    .flatten()
                    .map_or_else(|| format!("uid {uid}"), |u| u.name);
                return Some(format!("{} belongs to {owner}", p.display()));
            }
            if let Some(target) = target {
                // An absolute target replaces the folder in `join`.
                todo.push(p.parent().unwrap_or(Path::new("/")).join(target));
            } else if mode & 0o022 != 0 {
                return Some(format!(
                    "{} can be written by others than root",
                    p.display()
                ));
            }
        }
    }
    None
}

/// Where `aule init` puts a copy of aulë that only root can change, for the
/// service to run when the installed one (a Homebrew install) isn't root's.
pub const ROOT_COPY: &str = "/usr/local/bin/aule";

/// Whether [`ROOT_COPY`] is already a root-only copy of this binary.
#[must_use]
pub fn copy_is_current() -> bool {
    std::env::current_exe()
        .is_ok_and(|exe| is_root_only_copy(&exe, Path::new(ROOT_COPY), not_root_only))
}

/// Whether `dest` is a plain file with `exe`'s contents that only root can
/// change, going by `not_root_only`.
fn is_root_only_copy(
    exe: &Path,
    dest: &Path,
    not_root_only: impl Fn(&Path) -> Option<String>,
) -> bool {
    std::fs::symlink_metadata(dest).is_ok_and(|m| m.is_file())
        && not_root_only(dest).is_none()
        && matches!((sha256_file(exe), sha256_file(dest)), (Ok(a), Ok(b)) if a == b)
}

/// Why a copy at [`ROOT_COPY`] would be no safer: its folder, or the
/// nearest one above it that exists, isn't root's alone. `None` when a
/// copy there can be.
#[must_use]
pub fn copy_blocked() -> Option<String> {
    let mut dir = Path::new(ROOT_COPY).parent()?;
    while std::fs::symlink_metadata(dir).is_err() {
        dir = dir.parent()?;
    }
    not_root_only(dir)
}

/// Copies this binary to [`ROOT_COPY`], owned by root with mode 755, and
/// checks the result. An error if anyone but root could still change it
/// there (a `/usr/local/bin` that isn't root's).
pub fn install_copy() -> std::io::Result<PathBuf> {
    let dest = Path::new(ROOT_COPY);
    // Before anything is replaced there.
    if let Some(why) = copy_blocked() {
        return Err(std::io::Error::other(format!(
            "{why}, so a copy at {ROOT_COPY} would be no safer; nothing was copied"
        )));
    }
    let mut src = std::fs::File::open(std::env::current_exe()?)?;
    copy_binary(&mut src, dest, true)?;
    if let Some(why) = not_root_only(dest) {
        return Err(std::io::Error::other(format!(
            "copied aulë to {ROOT_COPY}, but {why}, so it is no safer there; \
             make that root's alone, or remove the copy"
        )));
    }
    Ok(dest.to_path_buf())
}

/// Copies the open file `src` to `dest` with mode 755, and owned by root
/// if `root_owned`. It is written under a temporary name in `dest`'s folder
/// and renamed into place, so `dest` is never half-written, and a link at
/// `dest` is replaced, not followed. Afterwards `dest` is read back: it
/// must be a plain file with that mode and owner, and hash to what was
/// read from `src`.
pub fn copy_binary(src: &mut std::fs::File, dest: &Path, root_owned: bool) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    let dir = dest
        .parent()
        .ok_or_else(|| std::io::Error::other("the copy needs a folder to go in"))?;
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(dir)?;
    }
    let tmp = dir.join(format!(".aule-copy.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut write = || -> std::io::Result<[u8; 32]> {
        use sha2::{Digest, Sha256};
        use std::io::{Read, Write};
        // create_new: never write through a file or link someone put there.
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&tmp)?;
        let mut hash = Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        if root_owned {
            std::os::unix::fs::fchown(&out, Some(0), Some(0))?;
        }
        out.set_permissions(std::fs::Permissions::from_mode(0o755))?;
        out.sync_all()?;
        std::fs::rename(&tmp, dest)?;
        Ok(hash.finalize().into())
    };
    let copied = write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    let meta = std::fs::symlink_metadata(dest)?;
    let ok = meta.is_file()
        && meta.mode() & 0o7777 == 0o755
        && (!root_owned || (meta.uid() == 0 && meta.gid() == 0))
        && sha256_file(dest)? == copied;
    if ok {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "{} isn't the copy that was just written (something else changed it)",
            dest.display()
        )))
    }
}

fn sha256_file(path: &Path) -> std::io::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut h)?;
    Ok(h.finalize().into())
}

/// Writes the service definition for `exe` and creates group `aule`, as
/// `packaging/install.sh` does. Doesn't start the service.
pub fn install(exe: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let template = LAUNCHD_PLIST;
    #[cfg(not(target_os = "macos"))]
    let template = SYSTEMD_UNIT;
    let text = render(template, exe)?;
    create_control_group()?;
    write_root_file(Path::new(DEFINITION), &text, 0o644)?;
    #[cfg(not(target_os = "macos"))]
    run("systemctl", &["daemon-reload"])?;
    Ok(())
}

/// Group `aule`: its members can run `aule status` and `aule drain`.
fn create_control_group() -> std::io::Result<()> {
    if matches!(nix::unistd::Group::from_name("aule"), Ok(Some(_))) {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        // An unused id, as for job users: dseditgroup's own pick is the
        // next gid after the groups, which is often the first user's uid.
        let id = free_id(600).ok_or_else(|| std::io::Error::other("no free gid from 600 up"))?;
        run(
            "dseditgroup",
            &[
                "-o",
                "create",
                "-r",
                "aulë control",
                "-i",
                &id.to_string(),
                "aule",
            ],
        )
    }
    #[cfg(not(target_os = "macos"))]
    run("groupadd", &["--system", "aule"])
}

/// Writes `text` to `path` as root's with `mode`, replacing it in one step.
fn write_root_file(path: &Path, text: &str, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let tmp = path.with_extension("aule-tmp");
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp)?;
        std::io::Write::write_all(&mut f, text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    // root:wheel on macOS, root:root on Linux: gid 0 either way.
    nix::unistd::chown(
        &tmp,
        Some(nix::unistd::Uid::from_raw(0)),
        Some(nix::unistd::Gid::from_raw(0)),
    )
    .map_err(std::io::Error::from)?;
    std::fs::rename(&tmp, path)
}

fn succeeds(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn run(cmd: &str, args: &[&str]) -> std::io::Result<()> {
    let st = Command::new(cmd).args(args).status()?;
    if st.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "{cmd} {} failed ({st})",
            args.join(" ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_homebrew_cellar_path_becomes_its_opt_link() {
        for (exe, want) in [
            (
                "/opt/homebrew/Cellar/aule/0.1.0/bin/aule",
                "/opt/homebrew/opt/aule/bin/aule",
            ),
            (
                "/home/linuxbrew/.linuxbrew/Cellar/aule/0.1.0_1/bin/aule",
                "/home/linuxbrew/.linuxbrew/opt/aule/bin/aule",
            ),
            ("/usr/local/bin/aule", "/usr/local/bin/aule"),
            ("/usr/bin/aule", "/usr/bin/aule"),
        ] {
            assert_eq!(stable_path(Path::new(exe)), Path::new(want), "{exe}");
        }
    }

    #[test]
    fn the_definitions_run_the_binary_they_are_rendered_for() {
        let exe = Path::new("/opt/homebrew/opt/aule/bin/aule");
        let unit = render(SYSTEMD_UNIT, exe).unwrap();
        assert!(
            unit.contains(
                "\nExecStart=/opt/homebrew/opt/aule/bin/aule run --config /etc/aule/aule.toml\n"
            ),
            "{unit}"
        );
        let plist = render(LAUNCHD_PLIST, exe).unwrap();
        assert!(
            plist.contains("<string>/opt/homebrew/opt/aule/bin/aule</string>"),
            "{plist}"
        );
        for t in [&unit, &plist] {
            assert!(!t.contains(TEMPLATE_BINARY), "{t}");
        }
    }

    #[test]
    fn the_unit_s_binary_is_read_from_systemctl_show() {
        let loaded = "LoadState=loaded\nExecStart={ path=/opt/x/aule ; argv[]=/opt/x/aule run --config /etc/aule/aule.toml ; ignore_errors=no ; start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }\n";
        assert_eq!(
            exec_start_path(loaded),
            Ok(Some(PathBuf::from("/opt/x/aule")))
        );
        // Property order isn't promised.
        let swapped = "ExecStart={ path=/usr/bin/aule ; argv[]=/usr/bin/aule run ; ignore_errors=no }\nLoadState=loaded\n";
        assert_eq!(
            exec_start_path(swapped),
            Ok(Some(PathBuf::from("/usr/bin/aule")))
        );
        assert_eq!(
            exec_start_path("LoadState=not-found\nExecStart=\n"),
            Ok(None)
        );
        // A unit that is there but has nothing to start is an error, not "not installed".
        assert!(exec_start_path("LoadState=loaded\nExecStart=\n").is_err());
        assert!(exec_start_path("LoadState=masked\n").is_err());
    }

    #[test]
    fn a_path_that_would_need_quoting_is_refused() {
        for exe in [
            "/Users/a b/bin/aule",
            "/x/a&b/aule",
            "/x/<a>/aule",
            "relative/aule",
            "/x/a\"b/aule",
        ] {
            assert!(render(SYSTEMD_UNIT, Path::new(exe)).is_err(), "{exe}");
        }
    }

    #[test]
    fn a_binary_someone_else_can_change_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("aule");
        std::fs::write(&exe, "").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Not run as root, the temp folder is the tester's.
        if !nix::unistd::geteuid().is_root() {
            assert!(not_root_only(&exe).is_some());
        }
        assert_eq!(not_root_only(Path::new("/")), None);
        // What can't be checked counts as changeable.
        assert!(not_root_only(Path::new("/nonexistent-aule/bin/aule")).is_some());
        assert!(not_root_only(Path::new("bin/aule")).is_some());
    }

    /// A made-up tree: path → (uid, mode, link target). Anything else is missing.
    fn tree(
        entries: &[(&str, u32, u32, Option<&str>)],
    ) -> impl Fn(&Path) -> std::io::Result<(u32, u32, Option<PathBuf>)> {
        let map: std::collections::HashMap<PathBuf, (u32, u32, Option<PathBuf>)> = entries
            .iter()
            .map(|&(p, uid, mode, t)| (PathBuf::from(p), (uid, mode, t.map(PathBuf::from))))
            .collect();
        move |p| {
            map.get(p)
                .cloned()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
        }
    }

    #[test]
    fn each_link_on_the_way_is_followed_one_hop_at_a_time() {
        const DIR: u32 = 0o755;
        // /opt/aule → /srv/cur → /usr/local, all links root's. The file
        // and its real path are root-only; /srv is ray's, so ray can
        // re-point /srv/cur.
        let base = [
            ("/", 0, DIR, None),
            ("/opt", 0, DIR, None),
            ("/opt/aule", 0, 0o777, Some("/srv/cur")),
            ("/opt/aule/bin", 0, DIR, None),
            ("/opt/aule/bin/aule", 0, DIR, None),
            ("/srv/cur", 0, 0o777, Some("../usr/local")),
            ("/srv/cur/..", 0, DIR, None),
            ("/srv/../usr/local", 0, DIR, None),
            ("/srv/../usr", 0, DIR, None),
            ("/srv/..", 0, DIR, None),
        ];
        let exe = Path::new("/opt/aule/bin/aule");
        let with_srv = |uid, mode| {
            let mut t = base.to_vec();
            t.push(("/srv", uid, mode, None));
            not_root_only_in(exe, tree(&t))
        };
        assert_eq!(with_srv(0, DIR), None);
        // (A name instead of "uid 1000" where the machine has such a user.)
        assert!(with_srv(1000, DIR).unwrap().starts_with("/srv belongs to "));
        assert_eq!(
            with_srv(0, 0o775).unwrap(),
            "/srv can be written by others than root"
        );
        // A link's own mode (always 777) isn't held against it.
        // A hop that can't be looked at counts as changeable.
        assert_eq!(
            not_root_only_in(exe, tree(&base)).unwrap(),
            "/srv can't be checked (entity not found)"
        );
        // A loop of links ends.
        let looped = [
            ("/", 0, DIR, None),
            ("/a", 0, 0o777, Some("/b")),
            ("/b", 0, 0o777, Some("/a")),
        ];
        assert_eq!(not_root_only_in(Path::new("/a"), tree(&looped)), None);
    }

    #[test]
    fn a_link_in_the_middle_of_the_path_is_followed_and_checked() {
        // /proc/self (Linux) and /var (macOS) are root-owned links.
        #[cfg(target_os = "linux")]
        let (through, lands_in) = ("/proc/self/root/etc/passwd", "/etc/passwd");
        #[cfg(target_os = "macos")]
        let (through, lands_in) = ("/var/db/../../etc/hosts", "/etc/hosts");
        // Root-only all the way: fine, links and all.
        assert_eq!(not_root_only(Path::new(lands_in)), None);
        if cfg!(target_os = "macos") {
            assert_eq!(not_root_only(Path::new(through)), None);
        }
        // A link (here the tester's, or in the tester's folder) on the way
        // to a root-only file is named, even though the file it reaches
        // and that file's real path are root-only.
        if !nix::unistd::geteuid().is_root() {
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("etc");
            std::os::unix::fs::symlink("/etc", &link).unwrap();
            let via = link.join(Path::new(lands_in).file_name().unwrap());
            assert!(via.exists());
            assert!(not_root_only(&via).is_some());
        }
        // A link loop ends.
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(dir.path().join("b"), dir.path().join("a")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("a"), dir.path().join("b")).unwrap();
        assert!(not_root_only(&dir.path().join("a/aule")).is_some());
        let _ = through;
        // A root-owned link is followed: /proc/self leads to /proc/<pid>,
        // which belongs to the tester.
        #[cfg(target_os = "linux")]
        if !nix::unistd::geteuid().is_root() {
            let why = not_root_only(Path::new("/proc/self")).unwrap();
            assert!(
                why.starts_with("/proc/") && why.contains("belongs to"),
                "{why}"
            );
        }
    }
    #[test]
    fn a_copy_replaces_what_was_there_and_matches_its_source() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        std::fs::write(&from, vec![7u8; 200_000]).unwrap();
        // A link where the copy goes.
        let dest = dir.path().join("new/bin/aule");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::write(&elsewhere, "old").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dest).unwrap();

        copy_binary(&mut std::fs::File::open(&from).unwrap(), &dest, false).unwrap();

        let meta = std::fs::symlink_metadata(&dest).unwrap();
        assert!(meta.is_file(), "the link is replaced, not followed");
        assert_eq!(meta.permissions().mode() & 0o7777, 0o755);
        assert_eq!(std::fs::read(&dest).unwrap(), std::fs::read(&from).unwrap());
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "old");
        let left: Vec<_> = std::fs::read_dir(dest.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["aule"], "no temporary file is left");
    }

    #[test]
    fn a_copy_makes_its_folder_and_a_failed_one_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        std::fs::write(&from, "aule").unwrap();
        let dest = dir.path().join("made/bin/aule");
        copy_binary(&mut std::fs::File::open(&from).unwrap(), &dest, false).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "aule");

        // A folder where the copy should go: the rename fails.
        let blocked = dir.path().join("blocked/aule");
        std::fs::create_dir_all(blocked.join("in-the-way")).unwrap();
        let err = copy_binary(&mut std::fs::File::open(&from).unwrap(), &blocked, false);
        assert!(err.is_err());
        let left: Vec<_> = std::fs::read_dir(blocked.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["aule"], "the temporary file is removed");
    }
    #[test]
    fn only_a_root_only_plain_file_with_the_same_contents_counts_as_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("exe");
        std::fs::write(&exe, "this aule").unwrap();
        let dest = dir.path().join("aule");
        let fine = |_: &Path| None;
        assert!(!is_root_only_copy(&exe, &dest, fine), "nothing there");

        std::fs::write(&dest, "this aule").unwrap();
        assert!(is_root_only_copy(&exe, &dest, fine));
        assert!(
            !is_root_only_copy(&exe, &dest, |_| Some("someone can change it".into())),
            "others can change it"
        );

        std::fs::write(&dest, "that aule").unwrap();
        assert!(!is_root_only_copy(&exe, &dest, fine), "other contents");

        // A link to this very binary is not a copy.
        std::fs::remove_file(&dest).unwrap();
        std::os::unix::fs::symlink(&exe, &dest).unwrap();
        assert!(!is_root_only_copy(&exe, &dest, fine), "a link");
    }
    #[test]
    fn ps_elapsed_times_are_read_in_every_form() {
        assert_eq!(parse_etime("  00:07\n"), Some(7));
        assert_eq!(parse_etime("12:34"), Some(754));
        assert_eq!(parse_etime("01:02:03"), Some(3723));
        assert_eq!(parse_etime("7-23:03:10"), Some(7 * 86400 + 82990));
        assert_eq!(parse_etime(""), None);
        assert_eq!(parse_etime("abc"), None);
        assert_eq!(parse_etime("1:2:3:4"), None);
    }
    #[test]
    fn a_definition_is_pointed_at_another_binary_and_keeps_its_other_lines() {
        let old = "/opt/homebrew/opt/aule/bin/aule";
        let new = "/usr/local/bin/aule";
        // Both shipped definitions, with an admin's own line added.
        for template in [SYSTEMD_UNIT, LAUNCHD_PLIST] {
            let mine = render(template, Path::new(old))
                .unwrap()
                .replace("[Service]\n", "[Service]\nEnvironment=MINE=1\n")
                .replace("<dict>\n", "<dict>\n  <!-- mine -->\n");
            let moved = repoint_text(&mine, old, new).unwrap();
            assert_eq!(moved, mine.replace(old, new));
            assert!(!moved.contains(old));
            assert!(
                repoint_text(&moved, old, new).is_none(),
                "nothing left to move"
            );
        }
        // Only the whole program path: not a longer path, not another key.
        let unit = "ExecStart=/opt/aule-old run\nExecStartPre=/opt/aule check\nWorkingDirectory=/opt/aule\n";
        assert!(repoint_text(unit, "/opt/aule", "/x").is_none());
        assert_eq!(
            repoint_text("ExecStart=/opt/aule\n", "/opt/aule", "/x").as_deref(),
            Some("ExecStart=/x\n")
        );
        let plist = "<string>/opt/aule/extra</string>\n";
        assert!(repoint_text(plist, "/opt/aule", "/x").is_none());
        // systemd's prefixes and spacing are kept.
        for (line, moved) in [
            ("ExecStart=-/opt/aule run\n", "ExecStart=-/x run\n"),
            ("ExecStart = @/opt/aule run\n", "ExecStart = @/x run\n"),
            ("ExecStart=+!/opt/aule\n", "ExecStart=+!/x\n"),
        ] {
            assert_eq!(
                repoint_text(line, "/opt/aule", "/x").as_deref(),
                Some(moved)
            );
        }
    }

    #[test]
    fn a_definition_init_can_t_edit_is_left_alone_and_a_missing_one_is_written_fresh() {
        let (from, to) = (Path::new("/opt/aule"), Path::new("/usr/local/bin/aule"));
        // No file: the shipped definition, for the new binary.
        assert_eq!(
            repointed(None, from, to, SYSTEMD_UNIT).unwrap(),
            render(SYSTEMD_UNIT, to).unwrap()
        );
        // The admin's own file, which starts aulë some other way: an error
        // that names the file, never the template over it.
        let mine = "[Service]\nExecStart=/bin/sh -c '/opt/aule run'\nLimitNOFILE=1\n";
        let err = repointed(Some(mine), from, to, SYSTEMD_UNIT).unwrap_err();
        assert!(err.to_string().contains(DEFINITION), "{err}");
        assert!(err.to_string().contains("nothing was changed"), "{err}");
        // A file that names it is edited, keeping the rest.
        let mine = "[Service]\nExecStart=/opt/aule run --config /srv/a.toml\nLimitNOFILE=1\n";
        assert_eq!(
            repointed(Some(mine), from, to, SYSTEMD_UNIT).unwrap(),
            "[Service]\nExecStart=/usr/local/bin/aule run --config /srv/a.toml\nLimitNOFILE=1\n"
        );
        // A path that would need quoting is refused before anything else.
        assert!(repointed(None, from, Path::new("/my builds/aule"), SYSTEMD_UNIT).is_err());
    }
}

//! The OS-specific parts of setting aulë up: creating a job user, and
//! running aulë as a system service (systemd on Linux, launchd on macOS).

use std::path::Path;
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

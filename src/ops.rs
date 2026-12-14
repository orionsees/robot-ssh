//! Everything robot-ssh does, as functions the GUI (and the small CLI) call
//! from worker threads.  Each takes a `say` callback for its log lines and
//! returns structured results for the UI.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::finder::{self, KeySet, SSH_PORT};
use crate::fleet::{self, Fleet, PubKey, Robot};
use crate::sshconf;

pub type Say<'a> = &'a dyn Fn(&str);

pub const APP: &str = "robot-ssh-gui";
const POWEROFF: &str = "/usr/bin/systemctl poweroff";
const SUDOERS_FILE: &str = "/etc/sudoers.d/robot-ssh-poweroff";
/// command -> Ubuntu package
const DEPENDENCIES: &[(&str, &str)] = &[
    ("ssh", "openssh-client"),
    ("ssh-keyscan", "openssh-client"),
    ("ssh-keygen", "openssh-client"),
    ("ip", "iproute2"),
];
pub const ASKPASS_ENV: &str = "ROBOT_SSH_GUI_ASKPASS";
pub const PASSWORD_ENV: &str = "ROBOT_SSH_GUI_PASSWORD";

// ── this PC ─────────────────────────────────────────────────────────────────

pub fn installed_bin() -> PathBuf {
    finder::home().join(".local").join("bin").join(APP)
}

pub fn desktop_file() -> PathBuf {
    finder::home().join(".local/share/applications").join(format!("{APP}.desktop"))
}

pub fn icon_file() -> PathBuf {
    finder::home().join(".local/share/icons/hicolor/256x256/apps").join(format!("{APP}.png"))
}

pub fn which(cmd: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).map(|p| p.join(cmd)).find(|p| p.is_file())
    })
}

pub fn missing_dependencies() -> Vec<(&'static str, &'static str)> {
    DEPENDENCIES.iter().copied().filter(|(c, _)| which(c).is_none()).collect()
}

pub fn apt_hint(missing: &[(&str, &str)]) -> String {
    let pkgs: BTreeSet<&str> = missing.iter().map(|(_, p)| *p).collect();
    format!("sudo apt install {}", pkgs.into_iter().collect::<Vec<_>>().join(" "))
}

pub fn own_key() -> Option<PubKey> {
    std::fs::read_to_string(sshconf::pubkey_path()).ok()?.lines().find_map(fleet::parse_key)
}

fn user_at_host() -> String {
    let user = std::env::var("USER").ok().filter(|u| !u.is_empty()).unwrap_or_else(|| {
        run_capture("id", &["-un"]).unwrap_or_else(|| "user".into())
    });
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_else(|_| "pc".into());
    format!("{user}@{host}")
}

fn run_capture(cmd: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(cmd).args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The binary ssh runs as ProxyCommand: the installed copy.
pub fn proxy_bin() -> PathBuf {
    installed_bin()
}

fn same_file_contents(a: &Path, b: &Path) -> bool {
    match (std::fs::read(a), std::fs::read(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

pub fn binary_is_current() -> bool {
    let Some(me) = crate::update::current_exe() else { return false };
    let inst = installed_bin();
    me == inst || same_file_contents(&me, &inst)
}

// ── running ssh ─────────────────────────────────────────────────────────────

pub struct Out {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl Out {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

/// Run a command with optional stdin, capturing output, killing it after
/// `timeout`.
pub fn run(mut cmd: Command, input: Option<&str>, timeout: Duration) -> Out {
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Out { code: 127, out: String::new(), err: e.to_string() },
    };
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        let text = text.to_string();
        std::thread::spawn(move || {
            let _ = stdin.write_all(text.as_bytes());
        });
    }
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let t_out = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = so.read_to_end(&mut s);
        s
    });
    let t_err = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = se.read_to_end(&mut s);
        s
    });
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                timed_out = true;
                break child.wait().ok();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => break None,
        }
    };
    let out = String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned();
    let mut err = String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned();
    if timed_out {
        err.push_str("\ntimed out");
        return Out { code: 255, out, err };
    }
    Out { code: status.and_then(|s| s.code()).unwrap_or(255), out, err }
}

fn ssh_cmd(robot: &str, extra: &[&str]) -> Command {
    let mut c = Command::new("ssh");
    if sshconf::config_path().exists() {
        c.arg("-F").arg(sshconf::config_path());
    }
    c.args(extra).arg(robot);
    c
}

/// Run a command on a robot with key login only.
pub fn ssh(robot: &str, command: &str, input: Option<&str>, timeout: Duration) -> Out {
    let mut c = ssh_cmd(robot, &["-o", "BatchMode=yes"]);
    c.arg(command);
    run(c, input, timeout)
}

/// Run a command on a robot, logging in with a password instead of a key.
/// ssh gets the password from this program in askpass mode.
fn ssh_with_password(robot: &str, password: &str, command: &str, input: &str) -> Out {
    let me = crate::update::current_exe().unwrap_or_else(installed_bin);
    let mut c = ssh_cmd(
        robot,
        &[
            "-o", "BatchMode=no",
            "-o", "PubkeyAuthentication=no",
            "-o", "PreferredAuthentications=password,keyboard-interactive",
            "-o", "NumberOfPasswordPrompts=1",
            "-o", "ControlMaster=no",
            "-o", "ControlPath=none",
        ],
    );
    c.arg(command)
        .env("SSH_ASKPASS", me)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env(ASKPASS_ENV, "1")
        .env(PASSWORD_ENV, password)
        .env("DISPLAY", std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into()));
    run(c, Some(input), Duration::from_secs(60))
}

/// A short description of why an ssh call failed.
pub fn ssh_problem(err: &str) -> String {
    if err.contains("Permission denied") {
        return "key refused".into();
    }
    if err.contains("Host key verification failed") || err.contains("IDENTIFICATION HAS CHANGED") {
        return "host key mismatch".into();
    }
    if err.contains("not found among") || err.contains("not registered") {
        return "not found".into();
    }
    if err.contains("Could not resolve hostname") {
        return "this PC is not set up".into();
    }
    err.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .last()
        .unwrap_or("failed")
        .to_string()
}

// ── status ──────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub enum Login {
    Ok,
    NotFound,
    KeyRefused,
    HostKeyMismatch,
    Other(String),
}

impl Login {
    pub fn from_problem(p: String) -> Login {
        match p.as_str() {
            "key refused" => Login::KeyRefused,
            "host key mismatch" => Login::HostKeyMismatch,
            "not found" => Login::NotFound,
            _ => Login::Other(p),
        }
    }

    pub fn text(&self) -> String {
        match self {
            Login::Ok => "ok".into(),
            Login::NotFound => "not found".into(),
            Login::KeyRefused => "key refused".into(),
            Login::HostKeyMismatch => "host key mismatch".into(),
            Login::Other(s) => s.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RobotState {
    pub ip: Option<String>,
    pub login: Login,
}

/// Address and login state of each robot; robots are checked in parallel
/// once located, and `each` is called as results come in.
pub fn status(names: &[String], say: Say, each: &(dyn Fn(&str, RobotState) + Sync)) {
    let ips = finder::locate_many(names, SSH_PORT, say);
    std::thread::scope(|s| {
        for name in names {
            let ip = ips.get(name).cloned();
            s.spawn(move || {
                let state = match ip {
                    None => RobotState { ip: None, login: Login::NotFound },
                    Some(ip) => {
                        let o = ssh(name, "true", None, Duration::from_secs(20));
                        let login = if o.ok() { Login::Ok } else { Login::from_problem(ssh_problem(&o.err)) };
                        RobotState { ip: Some(ip), login }
                    }
                };
                each(name, state);
            });
        }
    });
}

// ── install ─────────────────────────────────────────────────────────────────

/// Copy the fleet's host keys into this PC's registry.  Returns the robots
/// that have no keys in the fleet registry.
fn sync_registry(fl: &Fleet, robots: &[Robot], say: Say) -> std::io::Result<Vec<String>> {
    let fleet_keys = finder::load_registry(&fl.registry());
    let local = finder::load_registry(&finder::registry_path());
    let mut missing = Vec::new();
    for r in robots {
        let Some(keys) = fleet_keys.get(&r.name) else {
            missing.push(r.name.clone());
            continue;
        };
        let mine = local.get(&r.name);
        if mine.is_some_and(|m| m != keys) {
            say(&format!(
                "  ! {}: this PC had different host keys for it; using the fleet's (was the robot reflashed?)",
                r.name
            ));
        }
        if mine != Some(keys) {
            finder::write_registry_entry(&r.name, keys, &finder::registry_path())?;
        }
    }
    Ok(missing)
}

/// Copy this binary to ~/.local/bin (it is the ssh ProxyCommand) and add a
/// desktop launcher.
fn install_binary(fl: &Fleet) -> Result<String, String> {
    let me = crate::update::current_exe().ok_or("cannot find this program's path")?;
    let target = installed_bin();
    let dir = target.parent().unwrap();
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if me != target && !same_file_contents(&me, &target) {
        // Write beside it and rename: the old binary may be running.
        let tmp = dir.join(format!(".{APP}.new"));
        std::fs::copy(&me, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &target).map_err(|e| format!("{}: {e}", target.display()))?;
    }
    let desktop = desktop_file();
    if let Some(d) = desktop.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let icon = icon_file();
    let have_icon = icon.parent().is_some_and(|d| std::fs::create_dir_all(d).is_ok())
        && std::fs::write(&icon, crate::theme::ICON_PNG).is_ok();
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Robot SSH\nComment=Set up SSH access to the robot fleet\n\
         Exec=\"{}\" --fleet \"{}\"\nIcon={}\nStartupWMClass={APP}\nTerminal=false\nCategories=Network;Development;\n",
        target.display(),
        fl.dir.display(),
        if have_icon { icon.display().to_string() } else { "network-server".into() },
    );
    let _ = std::fs::write(&desktop, entry);
    let mut msg = format!("{}", target.display());
    let on_path = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|p| p == dir))
        .unwrap_or(false);
    if !on_path {
        msg.push_str(&format!(" ({} is not on PATH; fine for ssh, open a new terminal to use it there)", dir.display()));
    }
    Ok(msg)
}

/// Set up this PC: dependencies, binary, host keys, ssh key, ssh config.
/// Returns false if a step failed.
pub fn install(fl: &Fleet, say: Say) -> bool {
    let robots = match fl.load() {
        Ok(r) if !r.is_empty() => r,
        Ok(_) => {
            say(&format!("✖ no robots in {}; add one first", fl.conf().display()));
            return false;
        }
        Err(e) => {
            say(&format!("✖ {e}"));
            return false;
        }
    };

    let missing = missing_dependencies();
    if !missing.is_empty() {
        let cmds: Vec<&str> = missing.iter().map(|(c, _)| *c).collect();
        say(&format!("✖ [1/5] missing commands: {}\n      {}", cmds.join(", "), apt_hint(&missing)));
        return false;
    }
    say("✔ [1/5] dependencies   ok");

    match install_binary(fl) {
        Ok(m) => say(&format!("✔ [2/5] command        {m}")),
        Err(e) => {
            say(&format!("✖ [2/5] command        {e}"));
            return false;
        }
    }

    match sync_registry(fl, &robots, say) {
        Ok(unregistered) => {
            say(&format!(
                "✔ [3/5] host keys      {} robots in {}",
                robots.len() - unregistered.len(),
                finder::registry_path().display()
            ));
            for n in unregistered {
                say(&format!(
                    "  ! {n} has no host keys in {}; add it again from a PC that can see it",
                    fleet::REGISTRY_NAME
                ));
            }
        }
        Err(e) => {
            say(&format!("✖ [3/5] host keys      {e}"));
            return false;
        }
    }

    let key = sshconf::key_path();
    if key.exists() {
        say(&format!("✔ [4/5] ssh key        {} (existing)", key.display()));
    } else {
        let _ = finder::create_private_dir(&sshconf::ssh_dir());
        let o = run(
            {
                let mut c = Command::new("ssh-keygen");
                c.args(["-q", "-t", "ed25519", "-N", "", "-C", &user_at_host(), "-f"]).arg(&key);
                c
            },
            None,
            Duration::from_secs(30),
        );
        if !o.ok() {
            say(&format!("✖ [4/5] ssh key        ssh-keygen failed: {}", o.err.trim()));
            return false;
        }
        say(&format!("✔ [4/5] ssh key        created {}", key.display()));
    }

    match sshconf::write_config(&robots, &fl.dir, &proxy_bin()) {
        Ok(w) => {
            if let Some(b) = &w.backup {
                say(&format!("        backup         {}", b.display()));
            }
            if !w.legacy.is_empty() {
                say("        removed old hand-written robot entries:");
                for l in &w.legacy {
                    say(&format!("            | {l}"));
                }
            }
            let names: Vec<&str> = robots.iter().map(|r| r.name.as_str()).collect();
            say(&format!(
                "✔ [5/5] ssh config     {} ({}) for: {}",
                sshconf::config_path().display(),
                if w.changed { "updated" } else { "up to date" },
                names.join(" ")
            ));
        }
        Err(e) => {
            say(&format!("✖ [5/5] ssh config     {e}"));
            return false;
        }
    }
    true
}

// ── doctor ──────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub enum Fix {
    Install,
    AddRobot,
    Authorize(String),
    Reregister { name: String, ip: String },
}

#[derive(Clone, Debug)]
pub struct Check {
    pub ok: bool,
    pub msg: String,
    pub hint: Option<String>,
    pub fix: Option<Fix>,
}

fn check(ok: bool, msg: String, hint: &str, fix: Option<Fix>) -> Check {
    Check { ok, msg, hint: (!ok && !hint.is_empty()).then(|| hint.to_string()), fix: if ok { None } else { fix } }
}

/// The local checks: fast, no network.
pub fn doctor_local(fl: &Fleet) -> Vec<Check> {
    let mut checks = Vec::new();
    let robots = fl.load();
    let robots_ok = robots.as_ref().map(|r| !r.is_empty()).unwrap_or(false);
    checks.push(check(
        robots_ok,
        match &robots {
            Ok(r) => format!("fleet: {} robots in {}", r.len(), fl.conf().display()),
            Err(e) => format!("fleet: {e}"),
        },
        "add a robot (Robots → Add robot)",
        Some(Fix::AddRobot),
    ));
    let robots = robots.unwrap_or_default();

    let missing = missing_dependencies();
    checks.push(check(
        missing.is_empty(),
        if missing.is_empty() {
            "dependencies: ssh, ssh-keyscan, ssh-keygen, ip".into()
        } else {
            format!("dependencies: missing {}", missing.iter().map(|(c, _)| *c).collect::<Vec<_>>().join(", "))
        },
        &apt_hint(&missing),
        None,
    ));

    checks.push(check(
        binary_is_current(),
        format!("{APP} installed and current at {}", installed_bin().display()),
        "Set up this PC",
        Some(Fix::Install),
    ));

    let key = sshconf::key_path();
    checks.push(check(
        key.exists() && sshconf::pubkey_path().exists(),
        format!("ssh key {}", key.display()),
        "Set up this PC",
        Some(Fix::Install),
    ));

    let text = std::fs::read_to_string(sshconf::config_path()).unwrap_or_default();
    let names: BTreeSet<String> = robots.iter().map(|r| r.name.clone()).collect();
    let split = sshconf::split_config(&text, &names);
    let want = sshconf::config_block(&robots, &fl.dir, &proxy_bin());
    let other_tool = split.block.iter().any(|l| l.contains("find-robot --connect"));
    checks.push(check(
        split.block == want,
        format!("ssh config block in {} is current", sshconf::config_path().display()),
        if other_tool {
            "the block was written by the robot-ssh script; Set up this PC switches it to this app"
        } else {
            "Set up this PC"
        },
        Some(Fix::Install),
    ));
    checks.push(check(
        split.legacy.is_empty(),
        "no old hand-written robot entries in the ssh config".into(),
        "Set up this PC (removes them, keeping a backup)",
        Some(Fix::Install),
    ));

    let fleet_keys = finder::load_registry(&fl.registry());
    let local = finder::load_registry(&finder::registry_path());
    let stale: Vec<&str> = robots
        .iter()
        .filter(|r| fleet_keys.get(&r.name) != local.get(&r.name))
        .map(|r| r.name.as_str())
        .collect();
    checks.push(check(
        stale.is_empty(),
        format!(
            "host keys match the fleet registry{}",
            if stale.is_empty() { String::new() } else { format!(" (differ: {})", stale.join(", ")) }
        ),
        "Set up this PC",
        Some(Fix::Install),
    ));

    let (nets, _) = finder::local_networks();
    checks.push(check(
        !nets.is_empty(),
        format!(
            "networks to scan: {}",
            if nets.is_empty() { "none".into() } else { nets.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ") }
        ),
        "connect this PC to the robots' Wi-Fi",
        None,
    ));

    let term = terminal();
    checks.push(check(
        term.is_some(),
        match &term {
            Some(t) => format!("terminal for robot sessions: {}", t.name()),
            None => "terminal for robot sessions: none found".into(),
        },
        "install a terminal emulator, or set $TERMINAL",
        None,
    ));
    checks
}

/// The per-robot check for one state.
pub fn doctor_robot(name: &str, state: &RobotState) -> Check {
    let ip = state.ip.clone().unwrap_or_default();
    match &state.login {
        Login::Ok => check(true, format!("{name}: {ip}, key login works"), "", None),
        Login::NotFound => {
            let last = finder::load_cache().get(name).cloned();
            let hint = format!(
                "is it powered on and on the same Wi-Fi as this PC?{} If it was reflashed its host key \
                 changed, so it is no longer recognised: scan the network and re-register it.",
                last.as_ref().map(|l| format!(" (last seen at {l})")).unwrap_or_default()
            );
            check(
                false,
                format!("{name}: not found on this network"),
                &hint,
                Some(Fix::Reregister { name: name.into(), ip: last.unwrap_or_default() }),
            )
        }
        Login::KeyRefused => check(
            false,
            format!("{name}: at {ip}, but it does not accept this PC's key"),
            "authorize with the robot's password, or grant this PC's key from a PC with access",
            Some(Fix::Authorize(name.into())),
        ),
        Login::HostKeyMismatch => check(
            false,
            format!("{name}: at {ip}, but its host key is not the registered one"),
            "if it was reflashed, re-register it at this address",
            Some(Fix::Reregister { name: name.into(), ip }),
        ),
        Login::Other(p) => check(false, format!("{name}: at {ip}, ssh failed: {p}"), "", None),
    }
}

// ── access ──────────────────────────────────────────────────────────────────

/// Shell script appending the key on stdin to authorized_keys unless present.
/// The blob is base64, so it is safe inside single quotes.
fn grant_script(blob: &str) -> String {
    format!(
        "umask 077; mkdir -p ~/.ssh; f=~/.ssh/authorized_keys; touch $f; \
         if grep -qF '{blob}' $f; then echo already there; else \
         [ -s $f ] && [ \"$(tail -c1 $f)\" ] && echo >> $f; \
         cat >> $f && echo added; fi"
    )
}

/// Let `key` log in to each robot.  Returns per-robot results.
pub fn grant(key: &PubKey, robots: &[String], say: Say) -> BTreeMap<String, Result<String, String>> {
    say(&format!("granting {}  {}", key.label(), key.fingerprint()));
    let line = key.line() + "\n";
    let mut res = BTreeMap::new();
    for name in robots {
        let o = ssh(name, &grant_script(&key.blob), Some(&line), Duration::from_secs(60));
        let r = if o.ok() { Ok(o.out.trim().to_string()) } else { Err(ssh_problem(&o.err)) };
        say(&format!("  {name:<12} {}", match &r { Ok(s) => s.clone(), Err(e) => format!("✖ {e}") }));
        res.insert(name.clone(), r);
    }
    res
}

/// Copy this PC's key to a robot, logging in with its password.
pub fn authorize(name: &str, password: &str, say: Say) -> bool {
    let Some(key) = own_key() else {
        say(&format!("✖ no {}; set up this PC first", sshconf::pubkey_path().display()));
        return false;
    };
    let o = ssh_with_password(name, password, &grant_script(&key.blob), &(key.line() + "\n"));
    if o.ok() {
        say(&format!("  {name:<12} ✔ {}", o.out.trim()));
        true
    } else {
        let p = ssh_problem(&o.err);
        let p = if p == "key refused" { "wrong password (or password login is disabled)".into() } else { p };
        say(&format!("  {name:<12} ✖ {p}"));
        false
    }
}

#[derive(Clone, Debug)]
pub struct KeyEntry {
    pub key: PubKey,
    pub mine: bool,
}

pub fn list_keys(name: &str) -> Result<Vec<KeyEntry>, String> {
    let mine = own_key();
    let o = ssh(name, "cat ~/.ssh/authorized_keys", None, Duration::from_secs(30));
    if !o.ok() {
        return Err(ssh_problem(&o.err));
    }
    Ok(o.out
        .lines()
        .filter_map(fleet::parse_key)
        .map(|key| KeyEntry { mine: mine.as_ref().is_some_and(|m| m.blob == key.blob), key })
        .collect())
}

/// How to pick the key(s) to revoke.
#[derive(Clone, Debug)]
pub enum Who {
    Blob(String),
    Fingerprint(String),
    Comment(String),
}

impl Who {
    pub fn parse(arg: &str) -> Who {
        if let Some(k) = fleet::key_from_arg(arg) {
            Who::Blob(k.blob)
        } else if arg.trim().starts_with("SHA256:") {
            Who::Fingerprint(arg.trim().into())
        } else {
            Who::Comment(arg.trim().into())
        }
    }

    fn matches(&self, k: &PubKey) -> bool {
        match self {
            Who::Blob(b) => &k.blob == b,
            Who::Fingerprint(f) => &k.fingerprint() == f,
            Who::Comment(c) => &k.comment == c,
        }
    }
}

/// Remove matching keys from the robots.  Refuses to remove this PC's own
/// key unless `force`.
pub fn revoke(who: &Who, robots: &[String], force: bool, say: Say) -> bool {
    let mine = own_key();
    let mut ok = true;
    for name in robots {
        let o = ssh(name, "cat ~/.ssh/authorized_keys", None, Duration::from_secs(30));
        if !o.ok() {
            ok = false;
            say(&format!("  {name:<12} ✖ {}", ssh_problem(&o.err)));
            continue;
        }
        let (mut kept, mut removed) = (Vec::new(), Vec::new());
        for line in o.out.lines() {
            match fleet::parse_key(line) {
                Some(k) if who.matches(&k) => removed.push(k),
                _ => kept.push(line),
            }
        }
        if removed.is_empty() {
            say(&format!("  {name:<12} not there"));
            continue;
        }
        if !force && mine.as_ref().is_some_and(|m| removed.iter().any(|k| k.blob == m.blob)) {
            ok = false;
            say(&format!("  {name:<12} ✖ refused: that is this PC's own key and would lock it out"));
            continue;
        }
        let text: String = kept.iter().map(|l| format!("{l}\n")).collect();
        let w = ssh(
            name,
            "umask 077; cat > ~/.ssh/authorized_keys.robot-ssh && \
             mv ~/.ssh/authorized_keys.robot-ssh ~/.ssh/authorized_keys",
            Some(&text),
            Duration::from_secs(30),
        );
        if w.ok() {
            say(&format!("  {name:<12} removed {} key(s)", removed.len()));
        } else {
            ok = false;
            say(&format!("  {name:<12} ✖ {}", ssh_problem(&w.err)));
        }
    }
    ok
}

// ── fleet changes ───────────────────────────────────────────────────────────

pub fn validate_new_robot(name: &str, user: &str) -> Result<(), String> {
    if !fleet::valid_name(name) {
        return Err(format!("bad robot name '{name}' (letters, digits and '-')"));
    }
    if name == "localhost" {
        return Err("a robot can't be called localhost; give it a unique hostname first".into());
    }
    if !fleet::valid_user(user) {
        return Err(format!("bad user name '{user}' (lower-case letters, digits, '_' and '-')"));
    }
    Ok(())
}

/// Record a robot whose host keys were fetched (and shown to the user) with
/// [`finder::fetch_keys_for`].
pub fn add_robot(fl: &Fleet, name: &str, user: &str, ip: &str, keys: &KeySet, say: Say) -> Result<(), String> {
    validate_new_robot(name, user)?;
    finder::register(name, ip, keys).map_err(|e| e.to_string())?;
    finder::write_registry_entry(name, keys, &fl.registry()).map_err(|e| e.to_string())?;
    fl.set_entry(name, Some(user)).map_err(|e| e.to_string())?;
    let robots = fl.load()?;
    sshconf::write_config(&robots, &fl.dir, &proxy_bin()).map_err(|e| e.to_string())?;
    say(&format!(
        "added {name} (user {user}) at {ip} to {} and {}",
        fleet::CONF_NAME,
        fleet::REGISTRY_NAME
    ));
    for (kt, blob) in keys {
        say(&format!("  {kt:<22} {}", finder::fingerprint(blob)));
    }
    if !binary_is_current() {
        say("  next: Set up this PC (installs the ssh helper)");
    }
    say(&format!("  next: authorize {name}; then commit and push the fleet files so other PCs get it"));
    Ok(())
}

pub fn remove_robot(fl: &Fleet, name: &str, say: Say) -> Result<(), String> {
    if !fl.load()?.iter().any(|r| r.name == name) {
        return Err(format!("{name} is not in the fleet"));
    }
    fl.set_entry(name, None).map_err(|e| e.to_string())?;
    finder::write_registry_entry(name, &KeySet::new(), &fl.registry()).map_err(|e| e.to_string())?;
    finder::forget(name).map_err(|e| e.to_string())?;
    sshconf::write_config(&fl.load()?, &fl.dir, &proxy_bin()).map_err(|e| e.to_string())?;
    say(&format!("removed {name}. Commit and push; other PCs set up again."));
    Ok(())
}

// ── power ───────────────────────────────────────────────────────────────────

/// Once per robot: let its user run poweroff without a sudo password.
pub fn enable_shutdown(name: &str, user: &str, sudo_password: &str, say: Say) -> bool {
    if !fleet::valid_user(user) {
        say(&format!("  {name:<12} ✖ odd user name '{user}' in {}", fleet::CONF_NAME));
        return false;
    }
    let rule = format!("{user} ALL=(root) NOPASSWD: {POWEROFF}");
    // The password comes on stdin and is handed to each sudo by printf, a
    // shell builtin, so it never shows in a process list.  visudo checks
    // the rule first: a broken sudoers file would lock sudo out.
    let script = format!(
        "IFS= read -r p; t=$(mktemp) && echo '{rule}' > $t && \
         printf '%s\\n' \"$p\" | sudo -S -p '' visudo -cqf $t && \
         printf '%s\\n' \"$p\" | sudo -S -p '' install -m 0440 -o root -g root $t {SUDOERS_FILE}; \
         r=$?; rm -f $t; exit $r"
    );
    let o = ssh(name, &script, Some(&format!("{sudo_password}\n")), Duration::from_secs(60));
    if o.ok() {
        say(&format!("  {name:<12} ✔ can now be shut down from here"));
        true
    } else {
        let e = if o.err.contains("incorrect password") || o.err.contains("Sorry, try again") {
            "wrong sudo password".to_string()
        } else if o.err.contains("not in the sudoers") {
            format!("{user} may not use sudo")
        } else {
            ssh_problem(&o.err)
        };
        say(&format!("  {name:<12} ✖ {e}"));
        false
    }
}

pub fn shutdown(names: &[String], say: Say) -> bool {
    let mut ok = true;
    for name in names {
        let o = ssh(name, &format!("sudo -n -l {POWEROFF} >/dev/null 2>&1"), None, Duration::from_secs(20));
        if o.code == 1 {
            ok = false;
            say(&format!("  {name:<12} ✖ needs a sudo password; enable password-less shutdown once"));
            continue;
        }
        if !o.ok() {
            ok = false;
            say(&format!("  {name:<12} ✖ {}", ssh_problem(&o.err)));
            continue;
        }
        // The robot may drop the connection before ssh sees the exit status.
        let o = ssh(name, &format!("sudo -n {POWEROFF}"), None, Duration::from_secs(20));
        if (o.code == 0 || o.code == 255) && !o.err.contains("sudo") {
            say(&format!("  {name:<12} powering off"));
        } else {
            ok = false;
            say(&format!("  {name:<12} ✖ {}", ssh_problem(&o.err)));
        }
        // Close the shared connection now rather than leave it to time out.
        let _ = run(ssh_cmd(name, &["-O", "exit"]), None, Duration::from_secs(5));
    }
    ok
}

// ── opening sessions ────────────────────────────────────────────────────────

/// The terminal emulator this PC's user chose, and how to hand it a command.
#[derive(Clone, Debug)]
pub struct Terminal {
    pub program: String,
    /// Arguments that go before the command (e.g. `--` or `-e`).
    pub before: Vec<String>,
}

impl Terminal {
    pub fn name(&self) -> String {
        Path::new(&self.program).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.program.clone())
    }
}

/// How a known terminal takes the command to run.
fn exec_args(program: &str) -> Option<&'static [&'static str]> {
    let base = Path::new(program).file_name()?.to_str()?;
    Some(match base {
        "gnome-terminal" | "gnome-terminal.wrapper" | "ptyxis" | "kgx" | "gnome-console" => &["--"],
        "kitty" | "foot" | "footclient" | "xdg-terminal-exec" => &[],
        "wezterm" => &["start", "--"],
        "xfce4-terminal" | "mate-terminal" | "terminator" | "tilix" => &["-x"],
        "konsole" | "alacritty" | "ghostty" | "rio" | "xterm" | "uxterm" | "urxvt" | "rxvt" | "st" | "qterminal"
        | "deepin-terminal" | "x-terminal-emulator" => &["-e"],
        _ => return None,
    })
}

fn gsetting(schema: &str, key: &str) -> Option<String> {
    let v = run_capture("gsettings", &["get", schema, key])?;
    let v = v.trim().trim_matches('\'').trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// A terminal named by a setting (program, maybe with options), if installed.
fn terminal_from(command: &str, exec_arg: Option<String>) -> Option<Terminal> {
    let mut words = command.split_whitespace();
    let program = words.next()?.to_string();
    if which(&program).is_none() && !Path::new(&program).is_file() {
        return None;
    }
    let mut before: Vec<String> = words.map(String::from).collect();
    match exec_args(&program) {
        Some(a) => before.extend(a.iter().map(|s| s.to_string())),
        None => before.push(exec_arg.unwrap_or_else(|| "-e".into())),
    }
    Some(Terminal { program, before })
}

fn ini_value(path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().find_map(|l| l.trim().strip_prefix(key)?.trim_start().strip_prefix('=').map(|v| v.trim().to_string()))
}

/// The default terminal: $TERMINAL, then the desktop's own setting (GNOME,
/// Cinnamon, MATE, KDE, Xfce), then xdg-terminal-exec, the Debian
/// alternative, and finally any terminal that is installed.
fn find_terminal() -> Option<Terminal> {
    if let Some(t) = std::env::var("TERMINAL").ok().and_then(|t| terminal_from(&t, None)) {
        return Some(t);
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| finder::home().join(".config"));
    let from_desktop = if desktop.contains("cinnamon") {
        let s = "org.cinnamon.desktop.default-applications.terminal";
        gsetting(s, "exec").and_then(|t| terminal_from(&t, gsetting(s, "exec-arg")))
    } else if desktop.contains("mate") {
        let s = "org.mate.applications-terminal";
        gsetting(s, "exec").and_then(|t| terminal_from(&t, gsetting(s, "exec-arg")))
    } else if desktop.contains("kde") {
        ini_value(&config.join("kdeglobals"), "TerminalApplication").and_then(|t| terminal_from(&t, None))
    } else if desktop.contains("xfce") {
        ini_value(&config.join("xfce4/helpers.rc"), "TerminalEmulator").and_then(|t| terminal_from(&t, None))
    } else {
        // GNOME, Ubuntu, Budgie, Pantheon...: only a choice the user made;
        // the stock value is plain gnome-terminal even where it isn't installed.
        let s = "org.gnome.desktop.default-applications.terminal";
        gsetting(s, "exec").filter(|t| t != "gnome-terminal").and_then(|t| terminal_from(&t, gsetting(s, "exec-arg")))
    };
    from_desktop.or_else(|| {
        [
            "xdg-terminal-exec", "x-terminal-emulator", "ptyxis", "gnome-terminal", "kgx", "konsole", "xfce4-terminal",
            "mate-terminal", "tilix", "terminator", "kitty", "alacritty", "wezterm", "ghostty", "foot", "xterm",
        ]
        .iter()
        .find_map(|t| terminal_from(t, None))
    })
}

/// The default terminal, looked up once.
pub fn terminal() -> Option<Terminal> {
    static T: std::sync::OnceLock<Option<Terminal>> = std::sync::OnceLock::new();
    T.get_or_init(find_terminal).clone()
}

/// Open an interactive ssh session to the robot in the default terminal.
/// If ssh cannot connect the window stays open so the error can be read.
pub fn open_terminal(name: &str) -> Result<String, String> {
    let t = terminal().ok_or_else(|| format!("no terminal emulator found; run `ssh {name}` yourself"))?;
    let script = "ssh \"$1\"; [ $? -eq 255 ] && { printf '\\nCould not connect. Press Enter to close.'; read _; }";
    Command::new(&t.program)
        .args(&t.before)
        .args(["sh", "-c", script, "robot-ssh", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {e}", t.name()))?;
    Ok(format!("opened `ssh {name}` in {}", t.name()))
}

pub fn open_vscode(name: &str, user: &str) -> Result<String, String> {
    if which("code").is_none() {
        return Err("VS Code (`code`) is not on PATH".into());
    }
    let folder = format!("vscode-remote://ssh-remote+{name}/home/{user}");
    Command::new("code")
        .args(["--folder-uri", &folder])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(format!("opened VS Code on {name}"))
}

// ── git ─────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct GitInfo {
    pub repo: Option<String>,
    pub branch: String,
    pub fleet_changes: Vec<String>,
    pub ahead_behind: String,
}

fn git(dir: &Path, args: &[&str], timeout: Duration) -> Out {
    let mut c = Command::new("git");
    c.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    run(c, None, timeout)
}

pub fn git_info(fl: &Fleet) -> GitInfo {
    let t = Duration::from_secs(10);
    let top = git(&fl.dir, &["rev-parse", "--show-toplevel"], t);
    if !top.ok() {
        return GitInfo::default();
    }
    let branch = git(&fl.dir, &["rev-parse", "--abbrev-ref", "HEAD"], t).out.trim().to_string();
    let st = git(&fl.dir, &["status", "--porcelain", "--", fleet::CONF_NAME, fleet::REGISTRY_NAME], t);
    let ab = git(&fl.dir, &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"], t);
    let ahead_behind = if ab.ok() {
        let n: Vec<&str> = ab.out.split_whitespace().collect();
        match n.as_slice() {
            [behind, ahead] => format!("{ahead} ahead, {behind} behind the remote (as of the last fetch)"),
            _ => String::new(),
        }
    } else {
        "no upstream branch".into()
    };
    GitInfo {
        repo: Some(top.out.trim().to_string()),
        branch,
        fleet_changes: st.out.lines().map(str::to_string).collect(),
        ahead_behind,
    }
}

pub fn git_pull(fl: &Fleet, say: Say) -> bool {
    say("git pull --ff-only");
    let o = git(&fl.dir, &["pull", "--ff-only"], Duration::from_secs(120));
    for l in o.out.lines().chain(o.err.lines()) {
        say(&format!("  {l}"));
    }
    o.ok()
}

/// Commit only the two fleet files (whatever else is staged stays staged)
/// and push.
pub fn git_commit_push(fl: &Fleet, message: &str, say: Say) -> bool {
    let files = [fleet::CONF_NAME, fleet::REGISTRY_NAME];
    let t = Duration::from_secs(30);
    let mut args = vec!["add", "--"];
    args.extend(files);
    let o = git(&fl.dir, &args, t);
    if !o.ok() {
        say(&format!("✖ git add: {}", o.err.trim()));
        return false;
    }
    let mut args = vec!["commit", "-m", message, "--"];
    args.extend(files);
    let o = git(&fl.dir, &args, t);
    for l in o.out.lines() {
        say(&format!("  {l}"));
    }
    if !o.ok() {
        say(&format!("✖ git commit: {}", o.err.trim()));
        return false;
    }
    say("git push");
    let o = git(&fl.dir, &["push"], Duration::from_secs(120));
    for l in o.out.lines().chain(o.err.lines()) {
        say(&format!("  {l}"));
    }
    if !o.ok() {
        say("✖ push failed; the commit is local. Push it from a terminal (credentials may be needed).");
    }
    o.ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn remote_scripts_parse() {
        let rule = "astro ALL=(root) NOPASSWD: /usr/bin/systemctl poweroff";
        let shutdown = format!(
            "IFS= read -r p; t=$(mktemp) && echo '{rule}' > $t && \
             printf '%s\\n' \"$p\" | sudo -S -p '' visudo -cqf $t && \
             printf '%s\\n' \"$p\" | sudo -S -p '' install -m 0440 -o root -g root $t {}; \
             r=$?; rm -f $t; exit $r",
            super::SUDOERS_FILE
        );
        for script in [super::grant_script("AAAAC3NzaC1lZDI1NTE5AAAAIA=="), shutdown] {
            let st = std::process::Command::new("sh").args(["-n", "-c", &script]).status().unwrap();
            assert!(st.success(), "{script}");
        }
    }

    #[test]
    fn grant_script_appends_once() {
        let home = std::env::temp_dir().join(format!("rsg-grant-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/authorized_keys"), "ssh-ed25519 AAAAexisting old@pc").unwrap(); // no final newline
        let blob = "AAAAC3NzaC1lZDI1NTE5AAAAIA==";
        let line = format!("ssh-ed25519 {blob} new@pc\n");
        for want in ["added", "already there"] {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", &super::grant_script(blob)]).env("HOME", &home);
            let o = super::run(c, Some(&line), std::time::Duration::from_secs(5));
            assert_eq!(o.out.trim(), want);
        }
        let text = std::fs::read_to_string(home.join(".ssh/authorized_keys")).unwrap();
        assert_eq!(text, format!("ssh-ed25519 AAAAexisting old@pc\n{line}"));
        std::fs::remove_dir_all(home).unwrap();
    }
}

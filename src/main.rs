//! robot-ssh-gui: set up a PC to reach an SSH robot fleet whose IPs change,
//! and manage which PCs may log in.  The GUI counterpart of `robot-ssh`,
//! and also the ssh ProxyCommand that finds the robots.

mod app;
mod finder;
mod fleet;
mod ops;
mod settings;
mod sshconf;
mod theme;
mod update;

use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
robot-ssh-gui — reach robots by name (`ssh NAME`) although their IPs change

    robot-ssh-gui [--fleet DIR]            open the GUI
    robot-ssh-gui install [--fleet DIR]    set up this PC without the GUI
    robot-ssh-gui status  [--fleet DIR]    address and login state of every robot
    robot-ssh-gui doctor  [--fleet DIR]    check this PC's setup
    robot-ssh-gui add-robot NAME USER IP   add a robot (trusts the host key it shows now)
    robot-ssh-gui remove-robot NAME        drop a robot from the fleet
    robot-ssh-gui keys [ROBOT...]          the keys each robot accepts
    robot-ssh-gui grant KEY [ROBOT...]     let another PC in (KEY: .pub file or key text)
    robot-ssh-gui revoke WHO [ROBOT...]    remove a PC's key (comment, SHA256:..., or key)
    robot-ssh-gui locate NAME              print NAME's current IP
    robot-ssh-gui scan                     every SSH host on the subnet, named if known
    robot-ssh-gui proxy NAME PORT          ssh ProxyCommand (written to ~/.ssh/config)
    robot-ssh-gui update                   install the latest release (the GUI does this at start)
    robot-ssh-gui --version

A fleet is a directory with robots.conf (NAME USER per line) and
known_hosts_robots (the robots' host keys), the files robot-ssh uses.";

fn eprint(msg: &str) {
    eprintln!("robot-ssh-gui: {msg}");
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut fleet_arg: Option<PathBuf> = None;
    let mut rest: Vec<&str> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--fleet" {
            fleet_arg = it.next().map(PathBuf::from);
        } else if let Some(d) = a.strip_prefix("--fleet=") {
            fleet_arg = Some(PathBuf::from(d));
        } else {
            rest.push(a);
        }
    }

    let say = |m: &str| println!("{m}");
    let log = |m: &str| eprint(m);
    let fleet = || -> Result<fleet::Fleet, ExitCode> {
        settings::find_fleet(fleet_arg.clone(), &settings::Settings::load()).ok_or_else(|| {
            eprint("no fleet found; pass --fleet DIR (a directory with robots.conf)");
            ExitCode::from(2)
        })
    };

    match rest.as_slice() {
        [] => run_gui(fleet_arg),
        ["-h" | "--help" | "help"] => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        ["-V" | "--version" | "version"] => {
            println!("{} {}", ops::APP, update::VERSION);
            ExitCode::SUCCESS
        }
        ["update"] => match update::update(&say) {
            Ok(update::Outcome::UpToDate) => {
                println!("{} {} is the latest release", ops::APP, update::VERSION);
                ExitCode::SUCCESS
            }
            Ok(update::Outcome::Updated { version, paths }) => {
                for p in &paths {
                    println!("✔ {} is now {version}", p.display());
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprint(&e);
                ExitCode::FAILURE
            }
        },
        ["proxy", name, port] => {
            let Ok(port) = port.parse::<u16>() else { return ExitCode::from(2) };
            match finder::resolve(name, port, &log) {
                Ok(ip) => match finder::relay(&ip, port) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        eprint(&format!("{name} at {ip}: {e}"));
                        ExitCode::FAILURE
                    }
                },
                Err(e) => {
                    eprint(&e.to_string());
                    ExitCode::FAILURE
                }
            }
        }
        ["locate", name] => match finder::resolve(name, finder::SSH_PORT, &log) {
            Ok(ip) => {
                println!("{ip}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprint(&e.to_string());
                ExitCode::FAILURE
            }
        },
        ["scan"] => {
            let r = finder::scan(finder::SSH_PORT);
            for n in &r.notes {
                eprint(n);
            }
            println!("{} SSH hosts on {}", r.hosts.len(), r.nets.join(", "));
            for h in &r.hosts {
                println!(
                    "  {:<16} {:<12} {}",
                    h.ip,
                    h.name.as_deref().unwrap_or("-"),
                    h.fingerprint().unwrap_or_else(|| "(no host key)".into())
                );
            }
            if !r.missing.is_empty() {
                println!("  not found: {}", r.missing.join(", "));
            }
            ExitCode::SUCCESS
        }
        ["install"] => match fleet() {
            Ok(f) => {
                if !ops::install(&f, &say) {
                    return ExitCode::FAILURE;
                }
                println!("\nLooking for the robots...");
                cli_status(&f)
            }
            Err(c) => c,
        },
        ["status"] => match fleet() {
            Ok(f) => cli_status(&f),
            Err(c) => c,
        },
        ["doctor"] => match fleet() {
            Ok(f) => {
                let mut checks = ops::doctor_local(&f);
                let names: Vec<String> = f.load().unwrap_or_default().into_iter().map(|r| r.name).collect();
                let states = std::sync::Mutex::new(std::collections::BTreeMap::new());
                ops::status(&names, &log, &|n, s| {
                    states.lock().unwrap().insert(n.to_string(), s);
                });
                let states = states.into_inner().unwrap();
                for n in &names {
                    checks.push(ops::doctor_robot(n, &states[n]));
                }
                let mut problems = 0;
                for c in &checks {
                    println!("{} {}", if c.ok { "✔" } else { "✖" }, c.msg);
                    if !c.ok {
                        problems += 1;
                        if let Some(h) = &c.hint {
                            println!("  → {h}");
                        }
                    }
                }
                if problems == 0 {
                    println!("\nall good");
                    ExitCode::SUCCESS
                } else {
                    println!("\n{problems} problem(s)");
                    ExitCode::FAILURE
                }
            }
            Err(c) => c,
        },
        ["add-robot", name, user, ip] => match fleet() {
            Ok(f) => {
                let res = ops::validate_new_robot(name, user)
                    .and_then(|_| finder::fetch_keys_for(name, ip, finder::SSH_PORT))
                    .and_then(|keys| ops::add_robot(&f, name, user, ip, &keys, &say));
                match res {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        eprint(&e);
                        ExitCode::FAILURE
                    }
                }
            }
            Err(c) => c,
        },
        ["remove-robot", name] => match fleet().map(|f| ops::remove_robot(&f, name, &say)) {
            Ok(Ok(())) => ExitCode::SUCCESS,
            Ok(Err(e)) => {
                eprint(&e);
                ExitCode::FAILURE
            }
            Err(c) => c,
        },
        ["keys", robots @ ..] => match fleet().and_then(|f| pick(&f, robots)) {
            Ok(names) => {
                let mut ok = true;
                for n in &names {
                    match ops::list_keys(n) {
                        Ok(keys) => {
                            println!("{n}:");
                            for k in keys {
                                println!("  {}  {}{}", k.key.fingerprint(), k.key.label(), if k.mine { "  (this PC)" } else { "" });
                            }
                        }
                        Err(e) => {
                            ok = false;
                            println!("{n}: ✖ {e}");
                        }
                    }
                }
                if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
            }
            Err(c) => c,
        },
        ["grant", key, robots @ ..] => match fleet().and_then(|f| pick(&f, robots)) {
            Ok(names) => match fleet::key_from_arg(key) {
                Some(k) => {
                    let res = ops::grant(&k, &names, &say);
                    if res.values().all(Result::is_ok) { ExitCode::SUCCESS } else { ExitCode::FAILURE }
                }
                None => {
                    eprint("not a public key (pass a .pub file, or the 'ssh-ed25519 AAAA... comment' text)");
                    ExitCode::from(2)
                }
            },
            Err(c) => c,
        },
        ["revoke", who, robots @ ..] => {
            let force = robots.contains(&"--force");
            let robots: Vec<&str> = robots.iter().copied().filter(|r| *r != "--force").collect();
            match fleet().and_then(|f| pick(&f, &robots)) {
                Ok(names) => {
                    if ops::revoke(&ops::Who::parse(who), &names, force, &say) { ExitCode::SUCCESS } else { ExitCode::FAILURE }
                }
                Err(c) => c,
            }
        }
        // ssh runs us as SSH_ASKPASS with the prompt as the only argument.
        [prompt] if std::env::var(ops::ASKPASS_ENV).as_deref() == Ok("1") => askpass(prompt),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// The named robots (all of them if none), checked against the fleet.
fn pick(f: &fleet::Fleet, names: &[&str]) -> Result<Vec<String>, ExitCode> {
    let all: Vec<String> = f.load().map_err(|e| {
        eprint(&e);
        ExitCode::FAILURE
    })?.into_iter().map(|r| r.name).collect();
    let unknown: Vec<&&str> = names.iter().filter(|n| !all.iter().any(|a| a == **n)).collect();
    if !unknown.is_empty() {
        eprint(&format!("not in the fleet: {}", unknown.iter().map(|s| **s).collect::<Vec<_>>().join(", ")));
        return Err(ExitCode::from(2));
    }
    Ok(if names.is_empty() { all } else { names.iter().map(|s| s.to_string()).collect() })
}

/// Answer ssh's password prompt with the password the GUI handed down.
/// Anything else (a key passphrase, a yes/no question) is refused.
fn askpass(prompt: &str) -> ExitCode {
    let p = prompt.to_lowercase();
    if p.contains("passphrase") || p.contains("yes/no") || !p.contains("password") {
        return ExitCode::FAILURE;
    }
    match std::env::var(ops::PASSWORD_ENV) {
        Ok(pw) => {
            println!("{pw}");
            ExitCode::SUCCESS
        }
        Err(_) => ExitCode::FAILURE,
    }
}

fn cli_status(f: &fleet::Fleet) -> ExitCode {
    let robots = match f.load() {
        Ok(r) => r,
        Err(e) => {
            eprint(&e);
            return ExitCode::FAILURE;
        }
    };
    let names: Vec<String> = robots.iter().map(|r| r.name.clone()).collect();
    let states = std::sync::Mutex::new(std::collections::BTreeMap::new());
    ops::status(&names, &|m| eprint(m), &|n, s| {
        states.lock().unwrap().insert(n.to_string(), s);
    });
    let states = states.into_inner().unwrap();
    println!("  {:<12} {:<10} {:<16} login", "robot", "user", "ip");
    let mut refused = Vec::new();
    for r in &robots {
        let s = &states[&r.name];
        let mark = if s.login == ops::Login::Ok { "✔".to_string() } else { format!("✖ {}", s.login.text()) };
        if s.login == ops::Login::KeyRefused {
            refused.push(r.name.as_str());
        }
        println!("  {:<12} {:<10} {:<16} {mark}", r.name, r.user, s.ip.as_deref().unwrap_or("-"));
    }
    if !refused.is_empty() {
        println!("\nThis PC's key is not accepted by: {}.", refused.join(", "));
        println!("Authorize it in the GUI (asks each robot's password), or on a PC with access grant:");
        if let Some(k) = ops::own_key() {
            println!("    {}", k.line());
        }
    }
    ExitCode::SUCCESS
}

fn run_gui(fleet_arg: Option<PathBuf>) -> ExitCode {
    let mut viewport = eframe::egui::ViewportBuilder::default();
    if let Some(icon) = theme::icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport: viewport
            .with_title("Robot SSH")
            .with_app_id("robot-ssh-gui")
            .with_inner_size([1100.0, 760.0])
            .with_min_inner_size([760.0, 480.0]),
        ..Default::default()
    };
    match eframe::run_native(
        "Robot SSH",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, fleet_arg)))),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprint(&format!("cannot open a window: {e}"));
            ExitCode::FAILURE
        }
    }
}

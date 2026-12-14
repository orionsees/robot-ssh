//! Which fleet to open: remembered in ~/.config/robot-ssh-gui/settings.json.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::finder;
use crate::fleet::{CONF_NAME, Fleet};
use crate::sshconf;

fn path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| finder::home().join(".config"))
        .join(crate::ops::APP)
        .join("settings.json")
}

#[derive(Default, Clone)]
pub struct Settings {
    pub fleet_dir: Option<PathBuf>,
    pub recent: Vec<PathBuf>,
}

impl Settings {
    pub fn load() -> Settings {
        let Ok(text) = std::fs::read_to_string(path()) else { return Settings::default() };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { return Settings::default() };
        let paths = |k: &str| -> Vec<PathBuf> {
            v[k].as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(PathBuf::from)).collect())
                .unwrap_or_default()
        };
        Settings { fleet_dir: v["fleet_dir"].as_str().map(PathBuf::from), recent: paths("recent") }
    }

    pub fn save(&self) {
        let p = path();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let v = json!({
            "fleet_dir": self.fleet_dir.as_ref().map(|d| d.display().to_string()),
            "recent": self.recent.iter().map(|d| d.display().to_string()).collect::<Vec<_>>(),
        });
        let _ = std::fs::write(p, serde_json::to_string_pretty(&v).unwrap_or_default() + "\n");
    }

    pub fn remember(&mut self, dir: &Path) {
        self.fleet_dir = Some(dir.to_path_buf());
        self.recent.retain(|d| d != dir);
        self.recent.insert(0, dir.to_path_buf());
        self.recent.truncate(8);
        self.save();
    }
}

/// A directory with robots.conf in `start` or above it (also `robot-ssh/`
/// subdirectories on the way, the layout of the original repo).
fn search_up(start: &Path) -> Option<PathBuf> {
    for dir in start.ancestors() {
        for cand in [dir.to_path_buf(), dir.join("robot-ssh")] {
            if cand.join(CONF_NAME).is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// The fleet to open: --fleet, else the remembered one, else the one the
/// ssh config was set up for, else one found near the working directory or
/// this binary.
pub fn find_fleet(arg: Option<PathBuf>, settings: &Settings) -> Option<Fleet> {
    if let Some(dir) = arg {
        return Some(Fleet::new(dir));
    }
    let candidates = [settings.fleet_dir.clone(), sshconf::installed_fleet_dir()];
    for dir in candidates.into_iter().flatten() {
        if dir.join(CONF_NAME).is_file() {
            return Some(Fleet::new(dir));
        }
    }
    let cwd = std::env::current_dir().ok();
    let exe = crate::update::current_exe().and_then(|e| e.parent().map(Path::to_path_buf));
    [cwd, exe].into_iter().flatten().find_map(|d| search_up(&d)).map(Fleet::new)
}

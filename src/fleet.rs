//! The fleet: a directory holding `robots.conf` (robot name and login user)
//! and `known_hosts_robots` (each robot's SSH host keys, which are public).
//! Both files belong in git.  The format is the one `robot-ssh` uses.

use std::path::{Path, PathBuf};

use base64::Engine;

pub const CONF_NAME: &str = "robots.conf";
pub const REGISTRY_NAME: &str = "known_hosts_robots";
const KEY_TYPES: &[&str] = &["ssh-", "ecdsa-", "sk-"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Robot {
    pub name: String,
    pub user: String,
}

#[derive(Clone, Debug)]
pub struct Fleet {
    pub dir: PathBuf,
}

impl Fleet {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir: PathBuf = dir.into();
        let dir = dir.canonicalize().unwrap_or(dir);
        Fleet { dir }
    }

    pub fn conf(&self) -> PathBuf {
        self.dir.join(CONF_NAME)
    }

    pub fn registry(&self) -> PathBuf {
        self.dir.join(REGISTRY_NAME)
    }

    pub fn exists(&self) -> bool {
        self.conf().is_file()
    }

    /// Start an empty fleet in `dir`.
    pub fn create(dir: &Path) -> Result<Fleet, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let fleet = Fleet::new(dir);
        if fleet.exists() {
            return Ok(fleet);
        }
        let header = "# Robot fleet: one robot per line, its hostname and login user.\n\
                      # Add robots with robot-ssh-gui or `robot-ssh add-robot NAME USER IP`.\n\
                      # name       user\n";
        std::fs::write(fleet.conf(), header).map_err(|e| e.to_string())?;
        if !fleet.registry().exists() {
            crate::finder::write_private(&fleet.registry(), "").map_err(|e| e.to_string())?;
        }
        Ok(fleet)
    }

    /// Robots in file order.
    pub fn load(&self) -> Result<Vec<Robot>, String> {
        let path = self.conf();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut fleet = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let parts: Vec<&str> = line.split('#').next().unwrap_or("").split_whitespace().collect();
            if parts.is_empty() {
                continue;
            }
            if parts.len() != 2 || !valid_name(parts[0]) {
                return Err(format!("{CONF_NAME}:{}: expected 'NAME USER', got: {line}", n + 1));
            }
            fleet.push(Robot { name: parts[0].into(), user: parts[1].into() });
        }
        Ok(fleet)
    }

    /// Add or update NAME in robots.conf; `user = None` removes it.
    pub fn set_entry(&self, name: &str, user: Option<&str>) -> std::io::Result<()> {
        let path = self.conf();
        let text = std::fs::read_to_string(&path).unwrap_or_else(|_| "# name       user\n".into());
        let mut out: Vec<String> = Vec::new();
        let mut done = false;
        for line in text.lines() {
            let first = line.split('#').next().unwrap_or("").split_whitespace().next();
            if first == Some(name) {
                if let (Some(user), false) = (user, done) {
                    out.push(format!("{name:<12} {user}"));
                    done = true;
                }
                continue;
            }
            out.push(line.to_string());
        }
        if let (Some(user), false) = (user, done) {
            out.push(format!("{name:<12} {user}"));
        }
        std::fs::write(path, out.iter().map(|l| format!("{l}\n")).collect::<String>())
    }
}

/// Robot names: letters, digits and '-', not starting with '-'.
pub fn valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Login users: what `useradd` accepts by default.
pub fn valid_user(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

// ── public keys ─────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PubKey {
    pub kind: String,
    pub blob: String,
    pub comment: String,
}

impl PubKey {
    pub fn line(&self) -> String {
        format!("{} {} {}", self.kind, self.blob, self.comment).trim_end().to_string()
    }

    pub fn fingerprint(&self) -> String {
        crate::finder::fingerprint(&self.blob)
    }

    pub fn label(&self) -> &str {
        if self.comment.is_empty() { "(no comment)" } else { &self.comment }
    }
}

/// The key in a public key or authorized_keys line (options are skipped).
pub fn parse_key(line: &str) -> Option<PubKey> {
    if line.trim_start().starts_with('#') {
        return None;
    }
    let tokens: Vec<&str> = line.split_whitespace().collect();
    for i in 0..tokens.len().saturating_sub(1) {
        if KEY_TYPES.iter().any(|p| tokens[i].starts_with(p))
            && base64::engine::general_purpose::STANDARD.decode(tokens[i + 1]).is_ok()
        {
            return Some(PubKey {
                kind: tokens[i].into(),
                blob: tokens[i + 1].into(),
                comment: tokens[i + 2..].join(" "),
            });
        }
    }
    None
}

/// A public key given as a .pub file path or as the key text itself.
pub fn key_from_arg(arg: &str) -> Option<PubKey> {
    let arg = arg.trim();
    let expanded = match arg.strip_prefix("~/") {
        Some(rest) => crate::finder::home().join(rest),
        None => PathBuf::from(arg),
    };
    let text = if !arg.contains('\n') && expanded.is_file() {
        std::fs::read_to_string(&expanded).unwrap_or_default()
    } else {
        arg.to_string()
    };
    text.lines().find_map(parse_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("charizard"));
        assert!(valid_name("bot-2"));
        assert!(!valid_name("-bot"));
        assert!(!valid_name("bot_2"));
        assert!(!valid_name(""));
        assert!(valid_user("astro"));
        assert!(valid_user("_x-1"));
        assert!(!valid_user("Astro"));
        assert!(!valid_user("a b"));
    }

    #[test]
    fn keys() {
        let k = parse_key("no-pty ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA== me@pc extra").unwrap();
        assert_eq!(k.kind, "ssh-ed25519");
        assert_eq!(k.comment, "me@pc extra");
        assert!(parse_key("# ssh-ed25519 AAAA me").is_none());
        assert!(parse_key("ssh-ed25519 !!notbase64 me").is_none());
    }

    #[test]
    fn set_entry_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rsg-fleet-{}", std::process::id()));
        let f = Fleet::create(&dir).unwrap();
        f.set_entry("a", Some("u1")).unwrap();
        f.set_entry("b", Some("u2")).unwrap();
        f.set_entry("a", Some("u3")).unwrap();
        assert_eq!(
            f.load().unwrap(),
            vec![Robot { name: "a".into(), user: "u3".into() }, Robot { name: "b".into(), user: "u2".into() }]
        );
        f.set_entry("a", None).unwrap();
        assert_eq!(f.load().unwrap().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

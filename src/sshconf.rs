//! The marked robot block at the top of `~/.ssh/config`.
//!
//! Same markers as `robot-ssh`, so either tool can rewrite the other's block.
//! ssh takes the first value it finds for each option, so the block goes at
//! the top where a later `Host *` cannot override it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::finder;
use crate::fleet::Robot;

pub const BEGIN: &str = "# >>> robot-ssh >>>";
pub const END: &str = "# <<< robot-ssh <<<";

pub fn ssh_dir() -> PathBuf {
    finder::home().join(".ssh")
}
pub fn config_path() -> PathBuf {
    ssh_dir().join("config")
}
pub fn key_path() -> PathBuf {
    ssh_dir().join("id_ed25519")
}
pub fn pubkey_path() -> PathBuf {
    ssh_dir().join("id_ed25519.pub")
}

pub fn config_block(fleet: &[Robot], fleet_dir: &Path, proxy_bin: &Path) -> Vec<String> {
    let mut lines = vec![
        BEGIN.to_string(),
        "# Written by robot-ssh-gui; edits inside this block are overwritten.".into(),
        format!("# Fleet: {}", fleet_dir.display()),
    ];
    if !fleet.is_empty() {
        for r in fleet {
            lines.push(format!("Host {}", r.name));
            lines.push(format!("    User {}", r.user));
        }
        let names: Vec<&str> = fleet.iter().map(|r| r.name.as_str()).collect();
        lines.extend([
            format!("Host {}", names.join(" ")),
            format!("    ProxyCommand {} proxy %n %p", proxy_bin.display()),
            format!("    UserKnownHostsFile {}", finder::registry_path().display()),
            "    StrictHostKeyChecking yes".into(),
            format!("    IdentityFile {}", key_path().display()),
            "    IdentitiesOnly yes".into(),
            "    # one TCP connection per robot, reused by every ssh/scp/VS Code for 10 min".into(),
            "    ControlMaster auto".into(),
            format!("    ControlPath {}/cm-%C", ssh_dir().display()),
            "    ControlPersist 10m".into(),
            "    ServerAliveInterval 15".into(),
            "    ServerAliveCountMax 3".into(),
        ]);
    }
    lines.push(END.into());
    lines
}

/// `Host`/`Match` lines start a stanza.
fn is_stanza(line: &str) -> bool {
    keyword_rest(line, "host").is_some() || keyword_rest(line, "match").is_some()
}

/// For "  Keyword  rest", case-insensitive: Some(rest).
fn keyword_rest<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let t = line.trim_start();
    let head = t.get(..keyword.len())?;
    let rest = &t[keyword.len()..];
    (head.eq_ignore_ascii_case(keyword) && rest.starts_with(char::is_whitespace)).then(|| rest.trim_start())
}

fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with('#')
}

pub struct Split {
    pub block: Vec<String>,
    pub kept: Vec<String>,
    /// Hand-written `Host` stanzas outside the block that name only fleet
    /// robots (with the comments right above them).  They would shadow or
    /// duplicate the block, so the block's writer drops them.
    pub legacy: Vec<String>,
}

pub fn split_config(text: &str, names: &BTreeSet<String>) -> Split {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut block = Vec::new();
    if let Some(i) = lines.iter().position(|l| l == BEGIN) {
        if let Some(off) = lines[i..].iter().position(|l| l == END) {
            let j = i + off;
            block = lines[i..=j].to_vec();
            lines.drain(i..=j);
        }
    }

    let starts: Vec<usize> = (0..lines.len()).filter(|&k| is_stanza(&lines[k])).collect();
    let mut segments: Vec<&[String]> = vec![&lines[..starts.first().copied().unwrap_or(lines.len())]];
    for (n, &a) in starts.iter().enumerate() {
        let b = starts.get(n + 1).copied().unwrap_or(lines.len());
        segments.push(&lines[a..b]);
    }

    let mut kept: Vec<String> = Vec::new();
    let mut legacy: Vec<String> = Vec::new();
    for seg in segments {
        let hosts = seg.first().and_then(|l| keyword_rest(l, "host"));
        let only_fleet = hosts.is_some_and(|h| h.split_whitespace().all(|n| names.contains(n)));
        if !only_fleet {
            kept.extend_from_slice(seg);
            continue;
        }
        let mut lead = Vec::new();
        while kept.last().is_some_and(|l| is_comment(l)) {
            lead.insert(0, kept.pop().unwrap());
        }
        // trailing comments and blank lines describe whatever comes next
        let mut cut = seg.len();
        while cut > 1 && (seg[cut - 1].trim().is_empty() || is_comment(&seg[cut - 1])) {
            cut -= 1;
        }
        legacy.extend(lead);
        legacy.extend_from_slice(&seg[..cut]);
        kept.extend_from_slice(&seg[cut..]);
    }
    Split { block, kept, legacy }
}

/// The fleet directory named by the installed block, if there is one.
pub fn installed_fleet_dir() -> Option<PathBuf> {
    let text = std::fs::read_to_string(config_path()).ok()?;
    let split = split_config(&text, &BTreeSet::new());
    split
        .block
        .iter()
        .find_map(|l| l.strip_prefix("# Fleet: "))
        .map(PathBuf::from)
}

pub struct WriteOutcome {
    pub changed: bool,
    pub backup: Option<PathBuf>,
    pub legacy: Vec<String>,
}

pub fn write_config(fleet: &[Robot], fleet_dir: &Path, proxy_bin: &Path) -> std::io::Result<WriteOutcome> {
    finder::create_private_dir(&ssh_dir())?;
    let path = config_path();
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let names = fleet.iter().map(|r| r.name.clone()).collect();
    let Split { mut kept, legacy, .. } = split_config(&old, &names);
    while kept.first().is_some_and(|l| l.trim().is_empty()) {
        kept.remove(0);
    }
    let mut lines = config_block(fleet, fleet_dir, proxy_bin);
    if !kept.is_empty() {
        lines.push(String::new());
        lines.extend(kept);
    }
    let new = lines.join("\n") + "\n";
    if new == old {
        return Ok(WriteOutcome { changed: false, backup: None, legacy });
    }
    let mut backup = None;
    if !old.is_empty() {
        let stamp = timestamp();
        let mut b = path.with_file_name(format!("config.bak-{stamp}"));
        let mut n = 1;
        while b.exists() {
            n += 1;
            b = path.with_file_name(format!("config.bak-{stamp}-{n}"));
        }
        finder::write_private(&b, &old)?;
        backup = Some(b);
    }
    finder::write_private(&path, &new)?;
    Ok(WriteOutcome { changed: true, backup, legacy })
}

/// Local time as YYYYmmdd-HHMMSS, via date(1) to avoid a time-zone crate.
fn timestamp() -> String {
    std::process::Command::new("date")
        .arg("+%Y%m%d-%H%M%S")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            secs.to_string()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_drops_handwritten_robot_stanzas() {
        let names: BTreeSet<String> = ["bot".to_string()].into();
        let text = "Host other\n    User x\n\n# my robot\nHost bot\n    HostName 10.0.0.2\n\n# next\nHost *\n    ServerAliveInterval 5\n";
        let s = split_config(text, &names);
        assert!(s.block.is_empty());
        assert_eq!(s.legacy, vec!["# my robot", "Host bot", "    HostName 10.0.0.2"]);
        assert_eq!(s.kept, vec!["Host other", "    User x", "", "", "# next", "Host *", "    ServerAliveInterval 5"]);
    }

    #[test]
    fn split_extracts_block() {
        let text = format!("{BEGIN}\nHost a\n{END}\n\nHost b\n");
        let s = split_config(&text, &BTreeSet::new());
        assert_eq!(s.block.len(), 3);
        assert_eq!(s.kept, vec!["", "Host b"]);
    }

    #[test]
    fn hostname_is_not_host() {
        assert!(!is_stanza("    HostName 1.2.3.4"));
        assert!(is_stanza("host foo"));
        assert!(is_stanza("  Match all"));
    }
}

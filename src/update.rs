//! Self-update from the GitHub releases of this repo.  The GUI checks once at
//! start; `robot-ssh-gui update` does it from the command line.  The ssh
//! ProxyCommand never checks (it runs on every connection).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::ops::{self, APP};

pub const REPO: &str = "orionsees/robot-ssh";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Set to 1 to turn off the check at GUI start.
pub const NO_UPDATE_ENV: &str = "ROBOT_SSH_GUI_NO_UPDATE";
const MAX_BINARY: u64 = 256 << 20;

/// The release asset for this machine, e.g. robot-ssh-gui-linux-x86_64.
pub fn asset_name() -> String {
    format!("{APP}-linux-{}", std::env::consts::ARCH)
}

pub struct Release {
    pub version: String,
    url: String,
    sha256: Option<String>,
}

pub enum Outcome {
    UpToDate,
    Updated { version: String, paths: Vec<PathBuf> },
}

/// Whether the GUI should check at start: release builds only, unless turned off.
pub fn auto_enabled() -> bool {
    !cfg!(debug_assertions) && std::env::var(NO_UPDATE_ENV).as_deref() != Ok("1")
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .new_agent()
}

fn parse_version(v: &str) -> Vec<u64> {
    v.trim().trim_start_matches(['v', 'V']).split(['.', '-', '+']).map_while(|p| p.parse().ok()).collect()
}

/// a > b, comparing dotted numbers (missing parts count as 0).
pub fn newer(a: &str, b: &str) -> bool {
    let (mut a, mut b) = (parse_version(a), parse_version(b));
    let n = a.len().max(b.len());
    a.resize(n, 0);
    b.resize(n, 0);
    a > b
}

/// The latest release, if it is newer than this binary and has an asset for
/// this machine.
pub fn check() -> Result<Option<Release>, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let mut res = agent()
        .get(&url)
        .header("User-Agent", &format!("{APP}/{VERSION}"))
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| match e {
            ureq::Error::StatusCode(404) => "no release published yet".to_string(),
            e => format!("cannot reach GitHub: {e}"),
        })?;
    let body = res.body_mut().read_to_string().map_err(|e| e.to_string())?;
    let json: serde_json::Value = serde_json::from_str(&body).map_err(|e| format!("bad reply from GitHub: {e}"))?;
    let tag = json["tag_name"].as_str().ok_or("release has no tag")?;
    if !newer(tag, VERSION) {
        return Ok(None);
    }
    let want = asset_name();
    let asset = json["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|a| a["name"].as_str() == Some(&want)))
        .ok_or_else(|| format!("release {tag} has no {want}"))?;
    Ok(Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        url: asset["browser_download_url"].as_str().ok_or("asset has no URL")?.to_string(),
        sha256: asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).map(str::to_lowercase),
    }))
}

/// This binary's path.  After it has been replaced Linux reports
/// "PATH (deleted)"; strip that so a restart runs the new file.
pub fn current_exe() -> Option<PathBuf> {
    let p = std::env::current_exe().ok()?;
    let s = p.to_string_lossy();
    Some(s.strip_suffix(" (deleted)").map(PathBuf::from).unwrap_or(p))
}

/// The files to replace: this binary, and the installed copy (the ssh
/// ProxyCommand) if that is a different file.
fn targets() -> Vec<PathBuf> {
    let mut t: Vec<PathBuf> = current_exe().into_iter().collect();
    let inst = ops::installed_bin();
    if inst.is_file() && !t.iter().any(|p| same_file(p, &inst)) {
        t.push(inst);
    }
    t
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn download(rel: &Release) -> Result<Vec<u8>, String> {
    let mut res = agent()
        .get(&rel.url)
        .header("User-Agent", &format!("{APP}/{VERSION}"))
        .call()
        .map_err(|e| format!("download failed: {e}"))?;
    let mut bytes = Vec::new();
    res.body_mut()
        .with_config()
        .limit(MAX_BINARY)
        .reader()
        .read_to_end(&mut bytes)
        .map_err(|e| format!("download failed: {e}"))?;
    if let Some(want) = &rel.sha256 {
        let got: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        if &got != want {
            return Err("download is corrupt (sha256 mismatch)".into());
        }
    }
    if !bytes.starts_with(b"\x7fELF") {
        return Err("download is not a Linux binary".into());
    }
    Ok(bytes)
}

/// Write the new binary beside `target`, check that it runs, and rename it
/// over the old one (safe while the old one is running).
fn replace(target: &Path, bytes: &[u8], version: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = target.parent().ok_or("no parent directory")?;
    let tmp = dir.join(format!(".{APP}.update"));
    let err = |e: std::io::Error| format!("{}: {e}", target.display());
    std::fs::write(&tmp, bytes).map_err(err)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(err)?;
    let ok = std::process::Command::new(&tmp)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains(version));
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("the downloaded {version} does not run on this PC"));
    }
    std::fs::rename(&tmp, target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        err(e)
    })
}

/// Check for a newer release and install it over this binary and the
/// installed copy.  The running program keeps the old code until restarted.
pub fn update(say: ops::Say) -> Result<Outcome, String> {
    let Some(rel) = check()? else { return Ok(Outcome::UpToDate) };
    say(&format!("Updating {APP} {VERSION} → {}…", rel.version));
    let bytes = download(&rel)?;
    let mut paths = Vec::new();
    for t in targets() {
        replace(&t, &bytes, &rel.version)?;
        paths.push(t);
    }
    Ok(Outcome::Updated { version: rel.version, paths })
}

/// Start this binary again with the same arguments and exit.
pub fn restart(exe: &Path) -> ! {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _ = std::process::Command::new(exe).args(args).spawn();
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::newer;

    #[test]
    fn versions() {
        assert!(newer("v1.0.1", "1.0.0"));
        assert!(newer("v2", "1.9.9"));
        assert!(newer("1.10.0", "1.9.0"));
        assert!(!newer("v1.0.0", "1.0.0"));
        assert!(!newer("v1", "1.0.0"));
        assert!(!newer("0.9.0", "1.0.0"));
    }
}

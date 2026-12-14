//! Find a robot by its SSH host key when its IP keeps changing.
//!
//! A Rust port of `robot-ssh/find-robot`, using the very same files, so the
//! two tools can be used side by side:
//!   * `~/.ssh/known_hosts_robots`        registry: known_hosts lines keyed by robot name
//!   * `~/.cache/robot-ssh/last-ip.json`  the last address each robot was seen at
//!
//! Probe the PC's subnets for open SSH ports, ask every host for its host key,
//! and pick the machine whose key was registered under the name.  The last
//! address is tried first, so the scan only runs after the address changed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use sha2::{Digest, Sha256};

pub const SSH_PORT: u16 = 22;
const PROBE_TIMEOUT: Duration = Duration::from_millis(800); // LAN round trips are ~10 ms
const KEYSCAN_TIMEOUT: u32 = 3; // s
const MAX_HOSTS: u32 = 1024; // wider subnets are cut down to the PC's own /24
const PROBE_WORKERS: usize = 128;
/// Interfaces that are never the robots' network: Docker, VMs, VPNs, and the
/// Jetson's USB-device link (192.168.55.x).
const SKIP_IFACES: &[&str] = &["lo", "docker", "br-", "veth", "virbr", "tailscale", "l4tbr", "usb"];

/// A host key: (key type, base64 blob).
pub type HostKey = (String, String);
pub type KeySet = BTreeSet<HostKey>;
/// robot name -> its host keys
pub type Registry = BTreeMap<String, KeySet>;

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn registry_path() -> PathBuf {
    home().join(".ssh").join("known_hosts_robots")
}

pub fn cache_path() -> PathBuf {
    home().join(".cache").join("robot-ssh").join("last-ip.json")
}

// ── registry and cache ──────────────────────────────────────────────────────

pub fn load_registry(path: &Path) -> Registry {
    let mut reg = Registry::new();
    let Ok(text) = std::fs::read_to_string(path) else { return reg };
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 || line.trim_start().starts_with('#') {
            continue;
        }
        for name in parts[0].split(',') {
            reg.entry(name.to_string())
                .or_default()
                .insert((parts[1].to_string(), parts[2].to_string()));
        }
    }
    reg
}

/// Replace NAME's lines in a known_hosts-style registry (empty `keys` removes it).
pub fn write_registry_entry(name: &str, keys: &KeySet, path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let mut kept: Vec<String> = std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split_whitespace().next().is_some_and(|first| first != name))
        .map(str::to_string)
        .collect();
    kept.extend(keys.iter().map(|(kt, blob)| format!("{name} {kt} {blob}")));
    let text: String = kept.iter().map(|l| format!("{l}\n")).collect();
    write_private(path, &text)
}

pub fn load_cache() -> BTreeMap<String, String> {
    std::fs::read_to_string(cache_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn store_cache(cache: &BTreeMap<String, String>) {
    let path = cache_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(cache) {
        let _ = std::fs::write(path, text + "\n");
    }
}

pub fn save_cache(found: &BTreeMap<String, String>) {
    if found.is_empty() {
        return;
    }
    let mut cache = load_cache();
    cache.extend(found.iter().map(|(k, v)| (k.clone(), v.clone())));
    store_cache(&cache);
}

pub fn forget_cached(name: &str) {
    let mut cache = load_cache();
    if cache.remove(name).is_some() {
        store_cache(&cache);
    }
}

pub fn fingerprint(blob: &str) -> String {
    let raw = base64::engine::general_purpose::STANDARD.decode(blob).unwrap_or_default();
    let digest = Sha256::digest(raw);
    format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest))
}

// ── network ─────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct Net {
    pub iface: String,
    pub own: Ipv4Addr,
    pub base: u32,
    pub prefix: u8,
}

impl Net {
    fn new(iface: &str, own: Ipv4Addr, prefix: u8) -> Self {
        let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix as u32) };
        Net { iface: iface.into(), own, base: u32::from(own) & mask, prefix }
    }

    fn size(&self) -> u64 {
        1u64 << (32 - self.prefix as u32)
    }

    /// Usable host addresses (all of them for /31 and /32), minus our own.
    pub fn hosts(&self) -> Vec<Ipv4Addr> {
        let size = self.size() as u32;
        let range = if self.prefix >= 31 { 0..size } else { 1..size - 1 };
        range
            .map(|i| Ipv4Addr::from(self.base + i))
            .filter(|ip| *ip != self.own)
            .collect()
    }
}

impl fmt::Display for Net {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.base), self.prefix)
    }
}

/// Every IPv4 network the robots could be on, with notes about narrowed ones.
pub fn local_networks() -> (Vec<Net>, Vec<String>) {
    let mut nets = Vec::new();
    let mut notes = Vec::new();
    let out = match Command::new("ip").args(["-4", "-o", "addr", "show"]).output() {
        Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
        Err(e) => {
            notes.push(format!("cannot run `ip`: {e}"));
            return (nets, notes);
        }
    };
    for line in out.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }
        let (iface, cidr) = (fields[1], fields[3]);
        if SKIP_IFACES.iter().any(|p| iface.starts_with(p)) {
            continue;
        }
        let Some((ip, prefix)) = cidr.split_once('/') else { continue };
        let (Ok(ip), Ok(prefix)) = (ip.parse::<Ipv4Addr>(), prefix.parse::<u8>()) else { continue };
        if prefix > 32 {
            continue;
        }
        let mut net = Net::new(iface, ip, prefix);
        if net.size() > MAX_HOSTS as u64 {
            net = Net::new(iface, ip, 24);
            notes.push(format!("{iface} is {cidr}; scanning only {net}"));
        }
        nets.push(net);
    }
    (nets, notes)
}

/// The hosts among `ips` that accept a TCP connection on `port`.
pub fn probe_all(ips: &[Ipv4Addr], port: u16) -> Vec<Ipv4Addr> {
    let next = Arc::new(AtomicUsize::new(0));
    let found = Arc::new(Mutex::new(Vec::new()));
    let ips: Arc<Vec<Ipv4Addr>> = Arc::new(ips.to_vec());
    let workers: Vec<_> = (0..PROBE_WORKERS.min(ips.len()))
        .map(|_| {
            let (next, found, ips) = (next.clone(), found.clone(), ips.clone());
            std::thread::spawn(move || loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(ip) = ips.get(i) else { break };
                let addr = SocketAddr::from((*ip, port));
                if TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok() {
                    found.lock().unwrap().push(*ip);
                }
            })
        })
        .collect();
    for w in workers {
        let _ = w.join();
    }
    let mut found = std::mem::take(&mut *found.lock().unwrap());
    found.sort();
    found
}

pub fn open_ssh_hosts(port: u16) -> (Vec<Ipv4Addr>, Vec<Net>) {
    let (nets, _) = local_networks();
    let ips: Vec<Ipv4Addr> = nets.iter().flat_map(Net::hosts).collect();
    (probe_all(&ips, port), nets)
}

/// ip -> host keys.  ssh-keyscan does the hosts in parallel.
pub fn keyscan(ips: &[String], port: u16, timeout: u32) -> BTreeMap<String, KeySet> {
    let mut keys: BTreeMap<String, KeySet> = BTreeMap::new();
    if ips.is_empty() {
        return keys;
    }
    let out = Command::new("ssh-keyscan")
        .args(["-T", &timeout.to_string(), "-p", &port.to_string()])
        .args(ips)
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(out) = out else { return keys };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3 && !line.starts_with('#') {
            // "1.2.3.4" or "[1.2.3.4]:2222"
            let host = parts[0].trim_matches(|c| c == '[' || c == ']');
            let host = host.split("]:").next().unwrap_or(host).to_string();
            keys.entry(host).or_default().insert((parts[1].into(), parts[2].into()));
        }
    }
    keys
}

/// ip -> robot name, for every scanned host whose key is registered.
pub fn identify(scanned: &BTreeMap<String, KeySet>, registry: &Registry) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for (ip, keys) in scanned {
        for (name, known) in registry {
            if !keys.is_disjoint(known) {
                names.insert(ip.clone(), name.clone());
            }
        }
    }
    names
}

#[derive(Debug)]
pub enum LocateError {
    NotRegistered(String),
    NotFound { name: String, hosts: usize, nets: String },
}

impl fmt::Display for LocateError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            LocateError::NotRegistered(n) => write!(
                f,
                "'{n}' is not registered. Add it to the fleet once, while you know its address."
            ),
            LocateError::NotFound { name, hosts, nets } => write!(
                f,
                "{name} not found among {hosts} SSH hosts on {nets}. Is it powered on and on this network?"
            ),
        }
    }
}

/// The current IP of each of `names` that can be found.  Cached addresses are
/// checked first with one keyscan; the subnet is scanned (once) only for the
/// robots that moved.
pub fn locate_many(names: &[String], port: u16, log: &dyn Fn(&str)) -> BTreeMap<String, String> {
    let registry = load_registry(&registry_path());
    let cache = load_cache();
    let mut result = BTreeMap::new();

    let cached: Vec<String> = names
        .iter()
        .filter_map(|n| cache.get(n).cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let seen = identify(&keyscan(&cached, port, 1), &registry);
    for name in names {
        if let Some(ip) = cache.get(name) {
            if seen.get(ip) == Some(name) {
                result.insert(name.clone(), ip.clone());
            }
        }
    }

    let missing: Vec<&String> = names
        .iter()
        .filter(|n| !result.contains_key(*n) && registry.contains_key(*n))
        .collect();
    if missing.is_empty() {
        return result;
    }
    log(&format!(
        "{} not at the last known address; scanning the network…",
        missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
    ));
    let (hosts, _) = open_ssh_hosts(port);
    let hosts: Vec<String> = hosts.iter().map(|h| h.to_string()).collect();
    let found = identify(&keyscan(&hosts, port, KEYSCAN_TIMEOUT), &registry);
    let by_name: BTreeMap<String, String> = found.into_iter().map(|(ip, n)| (n, ip)).collect();
    save_cache(&by_name);
    for name in missing {
        if let Some(ip) = by_name.get(name) {
            result.insert(name.clone(), ip.clone());
        }
    }
    result
}

pub fn resolve(name: &str, port: u16, log: &dyn Fn(&str)) -> Result<String, LocateError> {
    let registry = load_registry(&registry_path());
    if !registry.contains_key(name) {
        return Err(LocateError::NotRegistered(name.into()));
    }
    let cached = load_cache().get(name).cloned();
    if let Some(ip) = &cached {
        let seen = identify(&keyscan(std::slice::from_ref(ip), port, 1), &registry);
        if seen.get(ip).map(String::as_str) == Some(name) {
            return Ok(ip.clone());
        }
    }
    log(&format!("{name} is not at {}; scanning...", cached.as_deref().unwrap_or("any known address")));
    let (hosts, nets) = open_ssh_hosts(port);
    let hosts: Vec<String> = hosts.iter().map(|h| h.to_string()).collect();
    let names = identify(&keyscan(&hosts, port, KEYSCAN_TIMEOUT), &registry);
    save_cache(&names.iter().map(|(ip, n)| (n.clone(), ip.clone())).collect());
    if let Some((ip, _)) = names.iter().find(|(_, n)| n.as_str() == name) {
        log(&format!("{name} is at {ip}"));
        return Ok(ip.clone());
    }
    Err(LocateError::NotFound {
        name: name.into(),
        hosts: hosts.len(),
        nets: nets.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", "),
    })
}

/// Pipe stdin/stdout to ip:port, which is all ssh wants from a ProxyCommand.
pub fn relay(ip: &str, port: u16) -> std::io::Result<()> {
    let addr: SocketAddr = format!("{ip}:{port}")
        .parse()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{e}")))?;
    let sock = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
    let mut up = sock.try_clone()?;
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 65536];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if up.write_all(&buf[..n]).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = up.shutdown(Shutdown::Write);
    });
    let mut down = sock;
    let mut stdout = std::io::stdout().lock();
    let mut buf = [0u8; 65536];
    loop {
        let n = down.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        stdout.write_all(&buf[..n])?;
        stdout.flush()?;
    }
}

// ── scan and register ───────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct ScanHost {
    pub ip: String,
    pub name: Option<String>,
    pub keys: KeySet,
}

impl ScanHost {
    /// The ed25519 fingerprint, or of whatever key there is.
    pub fn fingerprint(&self) -> Option<String> {
        self.keys
            .iter()
            .find(|(t, _)| t == "ssh-ed25519")
            .or_else(|| self.keys.iter().next())
            .map(|(_, b)| fingerprint(b))
    }
}

#[derive(Clone, Debug, Default)]
pub struct ScanResult {
    pub nets: Vec<String>,
    pub notes: Vec<String>,
    pub hosts: Vec<ScanHost>,
    pub missing: Vec<String>,
}

pub fn scan(port: u16) -> ScanResult {
    let registry = load_registry(&registry_path());
    let (nets, notes) = local_networks();
    let ips: Vec<Ipv4Addr> = nets.iter().flat_map(Net::hosts).collect();
    let open: Vec<String> = probe_all(&ips, port).iter().map(|h| h.to_string()).collect();
    let scanned = keyscan(&open, port, KEYSCAN_TIMEOUT);
    let names = identify(&scanned, &registry);
    save_cache(&names.iter().map(|(ip, n)| (n.clone(), ip.clone())).collect());
    let hosts = open
        .iter()
        .map(|ip| ScanHost {
            ip: ip.clone(),
            name: names.get(ip).cloned(),
            keys: scanned.get(ip).cloned().unwrap_or_default(),
        })
        .collect();
    let found: BTreeSet<&String> = names.values().collect();
    let missing = registry.keys().filter(|n| !found.contains(n)).cloned().collect();
    ScanResult { nets: nets.iter().map(|n| format!("{n} ({})", n.iface)).collect(), notes, hosts, missing }
}

/// The host keys served at `ip`, refusing ones that already belong to
/// another registered robot.
pub fn fetch_keys_for(name: &str, ip: &str, port: u16) -> Result<KeySet, String> {
    if ip.parse::<std::net::IpAddr>().is_err() {
        return Err(format!("'{ip}' is not an IP address"));
    }
    let keys = keyscan(&[ip.to_string()], port, KEYSCAN_TIMEOUT)
        .remove(ip)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| format!("no SSH host key from {ip} (is SSH running there?)"))?;
    for (other, known) in load_registry(&registry_path()) {
        if other != name && !keys.is_disjoint(&known) {
            return Err(format!(
                "{ip} is already registered as '{other}'; remove {other} first if that is wrong"
            ));
        }
    }
    Ok(keys)
}

/// Record `keys` (from [`fetch_keys_for`]) under `name` in this PC's registry.
pub fn register(name: &str, ip: &str, keys: &KeySet) -> std::io::Result<()> {
    write_registry_entry(name, keys, &registry_path())?;
    save_cache(&BTreeMap::from([(name.to_string(), ip.to_string())]));
    Ok(())
}

pub fn forget(name: &str) -> std::io::Result<()> {
    write_registry_entry(name, &KeySet::new(), &registry_path())?;
    forget_cached(name);
    Ok(())
}

// ── small file helpers ──────────────────────────────────────────────────────

pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Write a file readable by its owner only.
pub fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

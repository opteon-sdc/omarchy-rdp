//! Live server state for `omarchy-rdp status` and the Omarchy bar plugin.
//!
//! The running server keeps a small JSON file in `$XDG_RUNTIME_DIR/omarchy-rdp/`:
//! when it started, the config it is actually running with (so a changed
//! config can be flagged as "restart to apply"), and the connected client.
//! `status` combines it with systemd's view of the service and the config on
//! disk, and prints everything as one JSON document.

use std::fs;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::{Config, StoredCredentials};

pub const SERVICE: &str = "omarchy-rdp";

#[derive(Clone, Serialize, Deserialize)]
pub struct RuntimeState {
    pub pid: u32,
    pub started: u64,
    pub output: String,
    pub config: Config,
    pub session: Option<Session>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    /// Client address and port.
    pub peer: String,
    /// When the TCP connection came in (unix seconds).
    pub since: u64,
    /// Logged in (NLA passed) and receiving the desktop. Until then it is just
    /// a connection attempt, which may be a scanner on a public port.
    pub active: bool,
    /// The client's desktop size, once it has told us.
    pub width: u16,
    pub height: u16,
}

static STATE: Mutex<Option<RuntimeState>> = Mutex::new(None);

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn state_path() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    dir.is_absolute().then(|| dir.join("omarchy-rdp").join("state.json"))
}

fn write(state: &RuntimeState) {
    let Some(path) = state_path() else { return };
    let result = (|| -> Result<()> {
        fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(state)?)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if let Err(e) = result {
        tracing::debug!("could not write {}: {e:#}", path.display());
    }
}

fn update(f: impl FnOnce(&mut RuntimeState)) {
    let mut guard = STATE.lock().unwrap();
    if let Some(state) = guard.as_mut() {
        f(state);
        write(state);
    }
}

/// The server is up and listening.
pub fn started(config: &Config, output: &str) {
    let state = RuntimeState {
        pid: std::process::id(),
        started: now(),
        output: output.to_owned(),
        config: config.clone(),
        session: None,
    };
    write(&state);
    *STATE.lock().unwrap() = Some(state);
}

/// The server is going away.
pub fn stopped() {
    STATE.lock().unwrap().take();
    if let Some(path) = state_path() {
        let _ = fs::remove_file(path);
    }
}

/// A TCP connection came in (not yet logged in).
pub fn connecting(peer: &str) {
    update(|s| {
        s.session = Some(Session { peer: peer.to_owned(), since: now(), active: false, width: 0, height: 0 })
    });
}

/// The client logged in and is getting the desktop.
pub fn activated() {
    update(|s| {
        if let Some(session) = s.session.as_mut() {
            session.active = true;
        }
    });
}

/// The client reported its desktop size.
pub fn client_size(width: u16, height: u16) {
    update(|s| {
        if let Some(session) = s.session.as_mut() {
            (session.width, session.height) = (width, height);
        }
    });
}

/// The connection ended.
pub fn disconnected() {
    update(|s| s.session = None);
}

// ---------------------------------------------------------------------------
// `omarchy-rdp status`

#[derive(Serialize)]
struct Status {
    /// "active", "inactive", "failed", "activating", ... as systemd reports it.
    service: String,
    /// Starts with the desktop session.
    enabled: bool,
    /// The server's own state file says it is up (also true for a server
    /// started by hand, outside systemd).
    running: bool,
    started: Option<u64>,
    /// The config on disk differs from the one the server is running with.
    restart_needed: bool,
    /// The monitor being shared.
    output: Option<String>,
    session: Option<Session>,
    user: Option<String>,
    /// Problem reading credentials (e.g. wrong file mode), if any.
    credentials_error: Option<String>,
    fingerprint: Option<String>,
    config: Config,
    config_path: String,
    /// This machine's addresses, to show how to connect and to offer as bind addresses.
    addresses: Vec<Address>,
}

#[derive(Serialize)]
struct Address {
    interface: String,
    address: String,
    /// "tailscale", "wireguard", "lan" or "other".
    kind: &'static str,
}

fn systemctl(args: &[&str]) -> String {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

fn pid_alive(pid: u32) -> bool {
    // A server that crashed leaves its state file behind; check the process is
    // still there and is us.
    fs::read_link(format!("/proc/{pid}/exe"))
        .map(|exe| exe.file_name().is_some_and(|n| n.to_string_lossy().starts_with("omarchy-rdp")))
        .unwrap_or(false)
}

fn read_state() -> Option<RuntimeState> {
    let text = fs::read(state_path()?).ok()?;
    let state: RuntimeState = serde_json::from_slice(&text).ok()?;
    pid_alive(state.pid).then_some(state)
}

pub fn print_status() -> Result<()> {
    let config = Config::load()?;
    let state = read_state();
    let (user, credentials_error) = match StoredCredentials::load() {
        Ok(c) => (c.map(|c| c.username), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    let status = Status {
        service: systemctl(&["is-active", SERVICE]),
        enabled: systemctl(&["is-enabled", SERVICE]) == "enabled",
        running: state.is_some(),
        started: state.as_ref().map(|s| s.started),
        restart_needed: state.as_ref().is_some_and(|s| s.config != config),
        output: state.as_ref().map(|s| s.output.clone()),
        session: state.and_then(|s| s.session),
        user,
        credentials_error,
        fingerprint: crate::tls::current_fingerprint().ok().flatten(),
        config_path: Config::path().display().to_string(),
        config,
        addresses: addresses(),
    };
    println!("{}", serde_json::to_string(&status)?);
    Ok(())
}

fn addresses() -> Vec<Address> {
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a linked list that we walk read-only and free once.
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 {
        return out;
    }
    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the list returned above.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || ifa.ifa_flags & libc::IFF_UP as u32 == 0 {
            continue;
        }
        // SAFETY: ifa_addr is non-null and its family says which sockaddr it is.
        let ip: IpAddr = unsafe {
            match i32::from((*ifa.ifa_addr).sa_family) {
                libc::AF_INET => {
                    let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    IpAddr::from(u32::from_be(sa.sin_addr.s_addr).to_be_bytes())
                }
                libc::AF_INET6 => {
                    let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    IpAddr::from(sa.sin6_addr.s6_addr)
                }
                _ => continue,
            }
        };
        if ip.is_loopback() || matches!(ip, IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) == 0xfe80) {
            continue;
        }
        // SAFETY: ifa_name is a NUL-terminated string owned by the list.
        let interface = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned();
        // Container and VM bridges are never how a remote client reaches us.
        if ["docker", "br-", "veth", "virbr", "podman", "cni", "flannel"].iter().any(|p| interface.starts_with(p)) {
            continue;
        }
        out.push(Address { kind: address_kind(&interface, ip), interface, address: ip.to_string() });
    }
    // SAFETY: frees the list obtained above, exactly once.
    unsafe { libc::freeifaddrs(ifap) };
    // Tailscale/WireGuard first: those are the recommended way in. IPv4 before IPv6.
    let rank = |a: &Address| (match a.kind { "tailscale" => 0, "wireguard" => 1, "lan" => 2, _ => 3 }, a.address.contains(':'));
    out.sort_by_key(rank);
    out
}

fn address_kind(interface: &str, ip: IpAddr) -> &'static str {
    let tailscale_v4 = matches!(ip, IpAddr::V4(v4) if v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64);
    if interface.starts_with("tailscale") || tailscale_v4 {
        "tailscale"
    } else if interface.starts_with("wg") {
        "wireguard"
    } else if match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    } {
        "lan"
    } else {
        "other"
    }
}

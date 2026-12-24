//! Persistent `0600` Ed25519 device identity and local address discovery for Shelf sync.

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};

use iroh::SecretKey;
use shelf_protocol::DeviceId;

use crate::SyncError;

/// Filename of the private 32-byte Ed25519 node secret key inside Shelf's data directory.
pub const SYNC_IDENTITY_FILENAME: &str = "sync-identity.key";

/// Default UDP port used by Shelf sync listeners on LAN / Tailscale so static pairing tickets
/// remain valid across restarts without any central discovery server.
pub const DEFAULT_SYNC_PORT: u16 = 47_831;

/// Returns `<data_dir>/sync-identity.key`.
#[must_use]
pub fn identity_key_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SYNC_IDENTITY_FILENAME)
}

/// Loads the persisted 32-byte Ed25519 Iroh [`SecretKey`] from `<data_dir>/sync-identity.key`,
/// or atomically creates a fresh `0600` key on first run without a `0644` TOCTOU window or
/// concurrent first-run overwrite race.
pub fn load_or_create_secret_key(data_dir: &Path) -> Result<SecretKey, SyncError> {
    let path = identity_key_path(data_dir);
    if path.exists() {
        return read_and_tighten_key(&path);
    }

    std::fs::create_dir_all(data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700))?;
    }

    let key = SecretKey::generate();
    let tmp_path = data_dir.join(format!(
        ".{SYNC_IDENTITY_FILENAME}.tmp.{}",
        std::process::id()
    ));
    write_new_key_0600(&tmp_path, &key.to_bytes())?;

    // Atomic no-clobber publish: if another local process won the first-run race, discard our
    // temporary key and load the winning key so both processes share one identity.
    match std::fs::hard_link(&tmp_path, &path) {
        Ok(()) => {
            drop(std::fs::remove_file(&tmp_path));
            Ok(key)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            drop(std::fs::remove_file(&tmp_path));
            read_and_tighten_key(&path)
        }
        Err(err) => {
            drop(std::fs::remove_file(&tmp_path));
            Err(SyncError::Io(err))
        }
    }
}

fn read_and_tighten_key(path: &Path) -> Result<SecretKey, SyncError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)?;
        if (meta.permissions().mode() & 0o077) != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    let bytes = std::fs::read(path)?;
    let raw: [u8; 32] = bytes.try_into().map_err(|_| {
        SyncError::Endpoint(format!(
            "sync identity file {} must be exactly 32 bytes",
            path.display()
        ))
    })?;
    Ok(SecretKey::from_bytes(&raw))
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(identity): atomic 0600 secret key creation via OpenOptions::create_new + hard_link"
)]
fn write_new_key_0600(tmp_path: &Path, bytes: &[u8; 32]) -> Result<(), SyncError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Derives a globally unique, stable [`DeviceId`] from this device's persistent Ed25519
/// `EndpointId` so even two Macs or two Linux boxes never collide on HLC tie-breakers.
pub fn device_id_for_data_dir(data_dir: &Path) -> Result<DeviceId, SyncError> {
    let key = load_or_create_secret_key(data_dir)?;
    let eid = key.public().to_string();
    let prefix = if cfg!(target_os = "macos") {
        "mac"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "shelf"
    };
    let short = &eid[..eid.len().min(16)];
    Ok(DeviceId::new(format!("{prefix}:{short}")))
}

/// Returns a sensible default human-readable device label (`$SHELF_DEVICE_NAME` or hostname).
#[must_use]
pub fn default_device_label() -> String {
    if let Ok(name) = std::env::var("SHELF_DEVICE_NAME")
        && !name.trim().is_empty()
    {
        return name.trim().to_owned();
    }
    if let Ok(name) = std::env::var("HOSTNAME")
        && !name.trim().is_empty()
    {
        return name.trim().to_owned();
    }
    if cfg!(target_os = "macos") {
        "mac".to_owned()
    } else if cfg!(target_os = "linux") {
        "linux".to_owned()
    } else {
        "shelf-device".to_owned()
    }
}

/// Discovers candidate direct `ip:port` addresses for pairing tickets (primary LAN IPv4 plus
/// Tailscale CGNAT `100.64.0.0/10` IPv4 if routed, without external network traffic).
#[must_use]
pub fn detect_direct_addrs(port: u16) -> Vec<SocketAddr> {
    let mut ips: Vec<IpAddr> = Vec::new();
    // Probe default LAN route via unconnected UDP `connect` (zero packets sent on the wire).
    for probe in [
        SocketAddr::from((Ipv4Addr::new(192, 168, 0, 1), 80)),
        SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1), 80)),
        SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 80)),
        // Tailscale CGNAT route probe (100.64.0.1) discovers local Tailscale IP if active.
        SocketAddr::from((Ipv4Addr::new(100, 100, 100, 100), 80)),
    ] {
        if let Ok(sock) = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
            && sock.connect(probe).is_ok()
            && let Ok(local) = sock.local_addr()
        {
            let ip = local.ip();
            if !ip.is_unspecified() && !ip.is_loopback() && !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }
    ips.into_iter()
        .map(|ip| SocketAddr::new(ip, port))
        .collect()
}

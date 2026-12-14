//! Network share discovery via GVfs (`network:///`).
//!
//! Renamed from `gvfs.rs` (see the privileged-mount spec, §3.3). Discovery is
//! unchanged from before: piggyback on `gvfsd-network`'s own server/share browsing
//! (Avahi/SMB-browsing/WS-Discovery) via `gio::File::for_uri("network:///")`.
//!
//! What changed: mounting/unmounting no longer happens here (moved to
//! `crate::network::mount`, which performs real kernel `cifs`/`nfs` mounts via the
//! privileged helper). `NetworkShare.mount_point` is therefore no longer sourced from
//! `gio::VolumeMonitor::mounts()` (that only reflects GVfs/FUSE mounts, which we no
//! longer create) - instead it is computed by parsing `/proc/mounts` for network
//! mounts matching the share's `//host/share` (SMB) or `host:/export` (NFS) source
//! string.

use anyhow::Result;
use gio::prelude::*;
use std::path::PathBuf;

use crate::mount_table::{network_mounts, read_proc_mounts};
use crate::network::mount::is_persisted;
use crate::share_name::{same_source, source_key};

/// A network share, discovered via GVfs (`network:///`) or typed by the user.
#[derive(Debug, Clone)]
pub struct NetworkShare {
    /// Human-readable name (e.g. "media on fileserver").
    pub display_name: String,

    /// The GVfs URI (e.g. "smb://fileserver/media", "nfs://fileserver/export/media").
    pub uri: String,

    /// Protocol label parsed from the URI scheme (e.g. "SMB", "NFS", "DAV").
    pub protocol: String,

    /// Where this share's real kernel `cifs`/`nfs` mount is (per `/proc/mounts`),
    /// if it has one - not a GVfs/FUSE mount.
    pub mount_point: Option<PathBuf>,

    /// Whether `/etc/fstab` holds DriveDock's entry for this share ("permanently
    /// docked").
    pub persisted: bool,
}

impl NetworkShare {
    /// Identifies the share while an operation runs on it. Two spellings of one URI
    /// (typed and discovered, or differing in letter case) have the same key.
    pub fn busy_key(&self) -> String {
        mount_source_from_uri(&self.uri).map_or_else(|| self.uri.clone(), |s| source_key(&s))
    }

    fn protocol_from_uri(uri: &str) -> String {
        let scheme = uri.split(':').next().unwrap_or("").to_ascii_uppercase();
        match scheme.as_str() {
            "SMB" | "CIFS" => "SMB".to_string(),
            "NFS" => "NFS".to_string(),
            "DAV" | "DAVS" => "WebDAV".to_string(),
            "FTP" | "FTPS" | "SFTP" => "FTP".to_string(),
            other if !other.is_empty() => other.to_string(),
            _ => "Network".to_string(),
        }
    }
}

/// Discover network shares by enumerating GVfs's virtual `network:///` root, which
/// is populated by the `gvfsd-network` backend (itself doing the Avahi/SMB-browsing/
/// WS-Discovery work DriveDock does not reimplement), and add the `typed` shares it did
/// not find. Each share's `mount_point` is then found against a live `/proc/mounts`
/// snapshot, and its `persisted` flag against `/etc/fstab`. Network mounts directly under
/// `/mnt/` that no share accounts for are listed too, so they can be undocked.
pub async fn scan_network_shares(typed: &[NetworkShare]) -> Result<NetworkScan> {
    let mut problems = Vec::new();
    let mut shares: Vec<NetworkShare> = match enumerate_network_root().await {
        Ok(discovered) => discovered,
        Err(e) => {
            // gvfsd-network may not be running/installed - not fatal, but say so.
            tracing::warn!("Failed to enumerate network:/// (is gvfs-daemons running?): {e}");
            problems.push(format!("Could not browse the network (is gvfs-daemons running?): {e}"));
            Vec::new()
        }
    };
    let fstab = std::fs::read_to_string("/etc/fstab").unwrap_or_else(|e| {
        tracing::warn!("Failed to read /etc/fstab: {e}");
        String::new()
    });
    add_typed_shares(&mut shares, typed);

    problems.extend(add_mount_state(&mut shares, read_proc_mounts()));

    for share in &mut shares {
        share.persisted = is_persisted(&fstab, share);
    }

    tracing::info!("Found {} network shares", shares.len());
    Ok(NetworkScan { shares, problems })
}

/// The result of a network scan: the shares found, and what went wrong on the way
/// (worded for the user). A problem does not stop the scan, so the list may be partial.
#[derive(Debug)]
pub struct NetworkScan {
    pub shares: Vec<NetworkShare>,
    pub problems: Vec<String>,
}

/// Fill in each share's `mount_point` from a `/proc/mounts` read, and list the
/// unaccounted-for mounts. Returns the problem if the read failed; every share then
/// shows as unmounted.
fn add_mount_state(
    shares: &mut Vec<NetworkShare>,
    proc_mounts: std::io::Result<String>,
) -> Option<String> {
    match proc_mounts {
        Ok(proc_mounts) => {
            for share in shares.iter_mut() {
                share.mount_point = network_mount_point(&proc_mounts, &share.uri);
            }
            add_unlisted_mounts(shares, &proc_mounts);
            None
        }
        Err(e) => {
            tracing::warn!("Failed to read /proc/mounts; assuming all shares are unmounted: {e}");
            Some(format!("Could not read /proc/mounts, so mounted shares show as unmounted: {e}"))
        }
    }
}

/// Add the typed shares that are not listed already.
fn add_typed_shares(shares: &mut Vec<NetworkShare>, typed: &[NetworkShare]) {
    for share in typed {
        let source = mount_source_from_uri(&share.uri);
        if !shares.iter().any(|s| same_optional_source(mount_source_from_uri(&s.uri), source.as_deref())) {
            shares.push(share.clone());
        }
    }
}

/// Add the network mounts under `/mnt/` that no listed share accounts for, so a share
/// that discovery misses can still be opened and undocked.
fn add_unlisted_mounts(shares: &mut Vec<NetworkShare>, proc_mounts: &str) {
    for (source, dir) in network_mounts(proc_mounts) {
        if !is_helper_mount_point(&dir) {
            continue;
        }
        let Some(uri) = uri_from_mount_source(&source) else {
            continue;
        };
        if shares.iter().any(|s| {
            same_optional_source(mount_source_from_uri(&s.uri), Some(source.as_str()))
        }) {
            continue;
        }
        let name = source.rsplit(['/', ':']).find(|part| !part.is_empty());
        shares.push(NetworkShare {
            display_name: name.unwrap_or(&source).to_string(),
            protocol: NetworkShare::protocol_from_uri(&uri),
            uri,
            mount_point: Some(PathBuf::from(dir)),
            persisted: false,
        });
    }
}

/// Whether the helper would accept `dir` for an undock: a direct child of `/mnt` named
/// with letters, digits, `.`, `_` or `-` only (and no `..`).
fn is_helper_mount_point(dir: &str) -> bool {
    dir.strip_prefix("/mnt/").is_some_and(|name| {
        !name.is_empty()
            && !name.contains("..")
            && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    })
}

/// The inverse of `mount_source_from_uri`: `//host/share` becomes `smb://host/share`,
/// `host:/export` becomes `nfs://host/export`. `None` if the source is neither, or
/// does not survive the round trip.
fn uri_from_mount_source(source: &str) -> Option<String> {
    let escape = |s: &str, allowed: &str| glib::Uri::escape_string(s, Some(allowed), false);
    let uri = if let Some(rest) = source.strip_prefix("//") {
        let (host, path) = rest.split_once('/')?;
        format!("smb://{}/{}", escape(host, "[]:"), escape(path, "/"))
    } else {
        let (host, path) = source.split_once(":/")?;
        format!("nfs://{}/{}", escape(host, "[]:"), escape(path, "/"))
    };
    (mount_source_from_uri(&uri).as_deref() == Some(source)).then_some(uri)
}

/// Enumerate the top-level of GVfs's virtual `network:///` root (discovered servers),
/// then one level deeper for each server (its shares).
async fn enumerate_network_root() -> Result<Vec<NetworkShare>> {
    let mut shares = Vec::new();
    let network_root = gio::File::for_uri("network:///");

    let servers = enumerate_children(&network_root).await?;
    for server_info in servers {
        let Some(target_uri) = server_info.attribute_string("standard::target-uri") else {
            continue;
        };
        let server_file = gio::File::for_uri(&target_uri);

        // One level deeper: the shares exposed by this server.
        match enumerate_children(&server_file).await {
            Ok(children) => {
                for info in children {
                    let uri = info
                        .attribute_string("standard::target-uri")
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| target_uri.to_string());
                    shares.push(NetworkShare {
                        display_name: info.display_name().to_string(),
                        protocol: NetworkShare::protocol_from_uri(&uri),
                        uri,
                        mount_point: None,
                        persisted: false,
                    });
                }
            }
            Err(e) => {
                tracing::debug!("Could not enumerate shares for server {target_uri}: {e}");
            }
        }
    }

    Ok(shares)
}

/// Enumerate all children of a `gio::File` directory-like location.
async fn enumerate_children(dir: &gio::File) -> Result<Vec<gio::FileInfo>> {
    let enumerator = dir
        .enumerate_children_future(
            "standard::*",
            gio::FileQueryInfoFlags::NONE,
            glib::Priority::DEFAULT,
        )
        .await?;

    let mut infos = Vec::new();
    loop {
        let batch = enumerator
            .next_files_future(10, glib::Priority::DEFAULT)
            .await?;
        if batch.is_empty() {
            break;
        }
        infos.extend(batch);
    }
    Ok(infos)
}

// Kept for interface stability with the pre-privileged-mount design
// even though `scan_network_shares` no longer merges in
// `gio::VolumeMonitor::mounts()` - retained as a small, independently-tested pure
// helper in case discovery needs to filter a raw URI list again in the future.
#[allow(dead_code)]
pub(crate) fn is_network_uri(uri: &str) -> bool {
    const NETWORK_SCHEMES: &[&str] = &["smb", "cifs", "nfs", "dav", "davs", "ftp", "ftps", "sftp"];
    uri.split(':')
        .next()
        .map(|scheme| NETWORK_SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// The share at an address the user typed, such as `smb://nas.local/media`, named after
/// the last part of its path. The error is shown to the user.
pub fn share_from_address(address: &str) -> Result<NetworkShare, &'static str> {
    const EXPECTED: &str = "Enter an address such as smb://server/share or nfs://server/export";
    let (scheme, rest) = address.trim().split_once("://").ok_or(EXPECTED)?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(NetworkShare::protocol_from_uri(&scheme).as_str(), "SMB" | "NFS") {
        return Err("Only smb:// and nfs:// shares can be docked");
    }
    let mut parts = rest.split('/');
    let host = parts.next().unwrap_or_default();
    let path: Vec<&str> = parts.filter(|part| !part.is_empty()).collect();
    let Some(last) = path.last() else {
        return Err(EXPECTED);
    };
    if host.contains('@') {
        return Err("Leave the user name and password out; they are asked for next");
    }
    // The colons of a bracketed IPv6 address are not a port.
    let has_port = match host.strip_prefix('[') {
        Some(address) => !address.ends_with(']'),
        None => host.contains(':'),
    };
    if has_port {
        return Err("A port number is not supported");
    }

    let uri = format!("{scheme}://{host}/{}", path.join("/"));
    if mount_source_from_uri(&uri).is_none() {
        return Err(EXPECTED);
    }
    let display_name = percent_decode(last).ok_or(EXPECTED)?;

    Ok(NetworkShare {
        display_name,
        protocol: NetworkShare::protocol_from_uri(&uri),
        uri,
        mount_point: None,
        persisted: false,
    })
}

/// Convert a share URI (e.g. `smb://host/share`, `nfs://host/export/path`) into
/// the `mount.cifs`/`mount.nfs` "source" string kernel mounts use in `/proc/mounts`
/// (`//host/share` for CIFS, `host:/export/path` for NFS), percent-decoded. Returns
/// `None` for unsupported/unrecognized schemes (e.g. `dav://`, `ftp://` - those never
/// get a kernel mount under this design) and for URIs that do not decode.
pub(crate) fn mount_source_from_uri(uri: &str) -> Option<String> {
    let (scheme, rest) = uri.split_once("://")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.is_empty() {
        return None;
    }
    let host = percent_decode(host)?;
    let path = path
        .split('/')
        .map(percent_decode)
        .collect::<Option<Vec<_>>>()?
        .join("/");
    match scheme.to_ascii_lowercase().as_str() {
        "smb" | "cifs" => Some(format!("//{host}/{path}")),
        "nfs" => Some(format!("{host}:/{path}")),
        _ => None,
    }
}

/// Whether two optional mount sources are both present and name the same share, or
/// both absent (so two unsupported URIs still compare as before).
fn same_optional_source(a: Option<String>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_source(&a, b),
        (None, None) => true,
        _ => false,
    }
}

/// Percent-decode one URI segment. `None` for a bad escape, an encoded `/` or NUL, or
/// a result that is not UTF-8.
fn percent_decode(segment: &str) -> Option<String> {
    let bytes = glib::Uri::unescape_bytes(segment, Some("/")).ok()?;
    let decoded = String::from_utf8(bytes.to_vec()).ok()?;
    (!decoded.contains('\0')).then_some(decoded)
}

/// Where `uri` has a real kernel network mount, per a `/proc/mounts` snapshot.
pub(crate) fn network_mount_point(proc_mounts: &str, uri: &str) -> Option<PathBuf> {
    let source = mount_source_from_uri(uri)?;
    network_mounts(proc_mounts)
        .find(|(mount_source, _)| same_source(mount_source, &source))
        .map(|(_, dir)| PathBuf::from(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_protocol_from_uri() {
        assert_eq!(NetworkShare::protocol_from_uri("smb://host/share"), "SMB");
        assert_eq!(NetworkShare::protocol_from_uri("nfs://host/export"), "NFS");
        assert_eq!(NetworkShare::protocol_from_uri("dav://host/share"), "WebDAV");
    }

    #[test]
    fn test_share_from_address_names_the_share_after_its_path() {
        // (typed, URI, name, protocol)
        let cases = [
            ("smb://nas.local/media", "smb://nas.local/media", "media", "SMB"),
            ("  SMB://nas.local/media/  ", "smb://nas.local/media", "media", "SMB"),
            ("cifs://nas//media", "cifs://nas/media", "media", "SMB"),
            ("nfs://nas/export/films", "nfs://nas/export/films", "films", "NFS"),
            ("smb://nas/My%20Share", "smb://nas/My%20Share", "My Share", "SMB"),
            ("smb://nas/My Share", "smb://nas/My Share", "My Share", "SMB"),
            ("nfs://[fe80::1]/srv", "nfs://[fe80::1]/srv", "srv", "NFS"),
            // No ASCII letter or digit to name a mount point after.
            ("smb://nas/Фото", "smb://nas/Фото", "Фото", "SMB"),
        ];
        for (typed, uri, name, protocol) in cases {
            let share = share_from_address(typed).unwrap();
            assert_eq!(
                (share.uri.as_str(), share.display_name.as_str(), share.protocol.as_str()),
                (uri, name, protocol),
                "{typed}"
            );
        }
    }

    #[test]
    fn test_share_from_address_rejects_what_cannot_be_docked() {
        for typed in [
            "",
            "nas.local/media",
            "ftp://nas/media",
            "smb://nas",
            "smb://nas/",
            "smb:///media",
            "smb://me@nas/media",
            "smb://me:secret@nas/media",
            "smb://nas:445/media",
            "nfs://[fe80::1]:2049/srv",
            "smb://nas/bad%zz",
        ] {
            assert!(share_from_address(typed).is_err(), "{typed:?}");
        }
    }

    #[test]
    fn test_typed_shares_are_listed_once() {
        let share = |address| share_from_address(address).unwrap();
        let mut shares = vec![share("smb://nas/My%20Share")];
        add_typed_shares(
            &mut shares,
            &[
                // Discovered already.
                share("smb://nas/My Share"),
                share("nfs://nas/export"),
                share("nfs://nas/export/"), // typed twice
            ],
        );
        let uris: Vec<&str> = shares.iter().map(|s| s.uri.as_str()).collect();
        assert_eq!(uris, ["smb://nas/My%20Share", "nfs://nas/export"]);
    }

    #[test]
    fn test_unlisted_mounts_under_mnt_are_listed_once() {
        let mut shares = vec![share_from_address("smb://nas/media").unwrap()];
        let proc_mounts = "//nas/media /mnt/media cifs rw 0 0\n\
             //nas/My\\040Share /mnt/my-share cifs rw 0 0\n\
             //nas/My\\040Share /mnt/again cifs rw 0 0\n\
             nas:/export/films /mnt/films nfs4 rw 0 0\n\
             //nas/elsewhere /srv/elsewhere cifs rw 0 0\n\
             //nas/nested /mnt/nas/nested cifs rw 0 0\n\
             //nas/spaced /mnt/My\\040Dir cifs rw 0 0\n\
             /dev/sda1 /mnt/disk ext4 rw 0 0\n";
        add_unlisted_mounts(&mut shares, proc_mounts);
        let listed: Vec<_> = shares
            .iter()
            .map(|s| (s.uri.as_str(), s.display_name.as_str(), s.mount_point.clone()))
            .collect();
        assert_eq!(
            listed,
            [
                ("smb://nas/media", "media", None),
                ("smb://nas/My%20Share", "My Share", Some(PathBuf::from("/mnt/my-share"))),
                ("nfs://nas/export/films", "films", Some(PathBuf::from("/mnt/films"))),
            ]
        );
        assert_eq!(shares[1].protocol, "SMB");
        assert_eq!(shares[2].protocol, "NFS");
    }

    #[test]
    fn test_unreadable_proc_mounts_is_reported() {
        let mut shares = vec![share_from_address("smb://nas/media").unwrap()];
        let err = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let problem = add_mount_state(&mut shares, Err(err)).expect("a problem");
        assert!(problem.contains("/proc/mounts"), "{problem}");
        assert_eq!(shares.len(), 1);
        assert!(shares[0].mount_point.is_none());

        let ok = add_mount_state(&mut shares, Ok("//nas/media /mnt/media cifs rw 0 0\n".into()));
        assert!(ok.is_none());
        assert_eq!(shares[0].mount_point, Some(PathBuf::from("/mnt/media")));
    }

    #[test]
    fn test_is_network_uri() {
        assert!(is_network_uri("smb://host/share"));
        assert!(is_network_uri("nfs://host/export"));
        assert!(!is_network_uri("file:///mnt/data"));
    }

    #[test]
    fn test_mount_source_from_uri_smb() {
        assert_eq!(
            mount_source_from_uri("smb://fileserver/media"),
            Some("//fileserver/media".to_string())
        );
    }

    #[test]
    fn test_mount_source_from_uri_nfs() {
        assert_eq!(
            mount_source_from_uri("nfs://fileserver/export/media"),
            Some("fileserver:/export/media".to_string())
        );
    }

    #[test]
    fn test_mount_source_from_uri_unsupported_scheme() {
        assert_eq!(mount_source_from_uri("dav://host/share"), None);
    }

    #[test]
    fn test_mount_source_from_uri_percent_decodes() {
        let cases = [
            ("smb://fileserver/My%20Share", "//fileserver/My Share"),
            ("smb://fileserver/Caf%C3%A9", "//fileserver/Café"),
            ("smb://B%C3%BCro/media", "//Büro/media"),
            ("nfs://fileserver/my%20export/a", "fileserver:/my export/a"),
        ];
        for (uri, source) in cases {
            assert_eq!(mount_source_from_uri(uri).as_deref(), Some(source), "{uri}");
        }
        // Not an escape, a NUL, and bytes that are not UTF-8.
        for uri in ["smb://fs/a%zz", "smb://fs/a%00", "smb://fs/a%FF"] {
            assert_eq!(mount_source_from_uri(uri), None, "{uri}");
        }
    }

    #[test]
    fn test_network_mount_point_with_spaces_and_non_ascii() {
        let proc_mounts = "//fileserver/My\\040Share /mnt/myshare cifs rw 0 0\n\
             //fileserver/Café /mnt/caf cifs rw 0 0\n";
        assert!(network_mount_point(proc_mounts, "smb://fileserver/My%20Share").is_some());
        assert!(network_mount_point(proc_mounts, "smb://fileserver/Caf%C3%A9").is_some());
    }

    #[test]
    fn test_network_mount_point_ignores_host_and_smb_share_case() {
        let proc_mounts = "//nas.local/media /mnt/media cifs rw 0 0\n";
        assert_eq!(
            network_mount_point(proc_mounts, "smb://NAS.local/Media"),
            Some(PathBuf::from("/mnt/media"))
        );
    }

    #[test]
    fn test_busy_key_ignores_case() {
        let make = |uri: &str| NetworkShare {
            display_name: "m".into(),
            protocol: "SMB".into(),
            uri: uri.into(),
            mount_point: None,
            persisted: false,
        };
        assert_eq!(make("smb://NAS.local/Media").busy_key(), make("smb://nas.local/media").busy_key());
    }

    #[test]
    fn test_add_typed_shares_skips_one_differing_only_in_case() {
        let make = |uri: &str| NetworkShare {
            display_name: "media".into(),
            protocol: "SMB".into(),
            uri: uri.into(),
            mount_point: None,
            persisted: false,
        };
        let mut shares = vec![make("smb://nas.local/media")];
        add_typed_shares(&mut shares, &[make("smb://NAS.local/media")]);
        assert_eq!(shares.len(), 1);
        add_typed_shares(&mut shares, &[make("smb://nas.local/other")]);
        assert_eq!(shares.len(), 2);
    }

    #[test]
    fn test_network_mount_point_is_where_the_share_is_mounted() {
        // Mounted by hand, away from DriveDock's own /mnt/<name>.
        let proc_mounts = "//fileserver/My\\040Share /srv/team\\040files cifs rw 0 0\n";
        assert_eq!(
            network_mount_point(proc_mounts, "smb://fileserver/My%20Share"),
            Some(PathBuf::from("/srv/team files"))
        );
        assert_eq!(network_mount_point(proc_mounts, "smb://fileserver/other"), None);
    }

    #[test]
    fn test_network_mount_point() {
        let proc_mounts = "//fileserver/media /mnt/media-fileserver cifs rw,relatime 0 0\n\
             fileserver:/export/media /mnt/nfs-media nfs4 rw,relatime 0 0\n\
             /dev/sda1 / ext4 rw,relatime 0 0\n";
        assert!(network_mount_point(proc_mounts, "smb://fileserver/media").is_some());
        assert!(network_mount_point(proc_mounts, "nfs://fileserver/export/media").is_some());
        assert!(network_mount_point(proc_mounts, "smb://other/share").is_none());
    }
}

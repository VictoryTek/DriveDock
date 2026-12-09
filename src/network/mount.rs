//! Privileged network-share mount/unmount/persist orchestration.
//!
//! Network shares no longer mount via GVfs (session-scoped FUSE) - per the
//! privileged-mount spec, they get a real kernel `cifs`/`nfs` mount at a stable
//! system-wide path (`/mnt/<share-slug>`), performed by the root-executed
//! `drivedock-mount-helper` binary via `pkexec`. This module is the unprivileged
//! GUI-side half of that split: it collects credentials (if needed), builds the
//! JSON request, spawns the helper, and reports the result.

use anyhow::{anyhow, Context, Result};
use libadwaita as adw;
use serde::Serialize;
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};

use crate::dock::{self, DockResult};
use crate::mount_table::read_proc_mounts;
use crate::network::discover::{mount_source_from_uri, network_mount_point, NetworkShare};

/// Credentials collected from the user for a share that requires authentication.
/// Plain Rust strings - not tied to a `gio::MountOperation` signal (GVfs is no
/// longer performing the mount).
#[derive(Debug, Clone, Default)]
pub struct Credentials {
    pub username: String,
    pub password: String,
    pub domain: String,
}

#[derive(Serialize)]
struct MountRequest<'a> {
    share_name: &'a str,
    fs_type: &'a str,
    source: &'a str,
    mount_point: &'a str,
    options: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    domain: Option<&'a str>,
}

/// Sanitize a share's display name into the slug used for its mount point
/// (`/mnt/<slug>`) and, on the helper side, its credentials filename and fstab tag.
/// Mirrors `drivedock-mount-helper`'s own `slugify()` so the two agree on naming -
/// duplicated rather than shared, since the helper deliberately has no dependency
/// on this crate's non-`std` code (kept minimal/auditable, see the helper's doc
/// comment).
pub(crate) fn slugify(name: &str) -> String {
    name.chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

/// The kernel filesystem type (`cifs`/`nfs`) for a share's protocol label, or
/// `None` for protocols the privileged helper does not support mounting
/// (e.g. WebDAV, FTP - those remain GVfs-discoverable but not dock-able under this
/// design).
fn fs_type_for_protocol(protocol: &str) -> Option<&'static str> {
    match protocol {
        "SMB" => Some("cifs"),
        "NFS" => Some("nfs"),
        _ => None,
    }
}

/// Whether `fstab` holds the helper's tagged entry for the share called `share_name`.
pub(crate) fn is_persisted(fstab: &str, share_name: &str) -> bool {
    let tag = format!("# drivedock:{}", slugify(share_name));
    fstab
        .lines()
        .map(str::trim)
        .any(|line| !line.starts_with('#') && line.ends_with(&tag))
}

fn mount_point_for(share: &NetworkShare) -> String {
    format!("/mnt/{}", slugify(&share.display_name))
}

/// What connecting to a typed share should do.
#[derive(Debug, PartialEq, Eq)]
pub enum Connect {
    Dock,
    DockedAt(PathBuf),
    /// Another source, given here, already uses this share's name. Listing the share
    /// would let its row replace that one's mount, credentials and fstab entry.
    NameTaken(String),
}

/// Rename a typed `share` after DriveDock's fstab entry for its source, or else after
/// the `/mnt` directory it is mounted on, so that no second mount point, credentials
/// file or fstab entry is made for it.
fn adopt_name(share: &mut NetworkShare, proc_mounts: &str, fstab: &str) {
    let Some(source) = mount_source_from_uri(&share.uri) else {
        return;
    };
    let tagged = fstab.lines().map(str::trim).find_map(|line| {
        let (entry, slug) = line.split_once("# drivedock:")?;
        let field = entry.split_ascii_whitespace().next()?;
        (!line.starts_with('#') && field.replace("\\040", " ") == source).then(|| slug.to_string())
    });
    let mounted = || {
        let dir = network_mount_point(proc_mounts, &share.uri)?;
        let name = dir.strip_prefix("/mnt").ok()?.to_str()?;
        (slugify(name) == name && !name.is_empty()).then(|| name.to_string())
    };
    if let Some(name) = tagged.or_else(mounted) {
        share.display_name = name;
    }
}

/// Decide from `/proc/mounts` and `/etc/fstab` contents what connecting to `share`
/// should do.
fn check_connect(share: &NetworkShare, proc_mounts: &str, fstab: &str) -> Connect {
    let source = mount_source_from_uri(&share.uri).unwrap_or_default();
    let mount_point = mount_point_for(share);
    let tag = format!("# drivedock:{}", slugify(&share.display_name));

    let other = proc_mounts
        .lines()
        .chain(fstab.lines())
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let (other, dir, fs_type) = (fields.next()?, fields.next()?, fields.next()?);
            // Compared as paths: fstab may write `/mnt/name/`.
            let uses_name = Path::new(dir) == Path::new(&mount_point) || line.ends_with(&tag);
            (uses_name && fs_type != "autofs").then(|| other.replace("\\040", " "))
        })
        .find(|other| *other != source);
    if let Some(other) = other {
        return Connect::NameTaken(other);
    }

    match network_mount_point(proc_mounts, &share.uri) {
        Some(dir) => Connect::DockedAt(dir),
        None => Connect::Dock,
    }
}

/// `adopt_name`, then `check_connect`, against the running system.
pub fn connect_check(share: &mut NetworkShare) -> Result<Connect> {
    let proc_mounts = read_proc_mounts().context("failed to read /proc/mounts")?;
    let fstab = match std::fs::read_to_string("/etc/fstab") {
        Ok(fstab) => fstab,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("failed to read /etc/fstab"),
    };
    adopt_name(share, &proc_mounts, &fstab);
    Ok(check_connect(share, &proc_mounts, &fstab))
}

/// The directory to undock `share` from: where it is mounted, which is not
/// `/mnt/<slug>` if it was docked under another name.
fn unmount_point(share: &NetworkShare) -> String {
    match &share.mount_point {
        Some(dir) => dir.display().to_string(),
        None => mount_point_for(share),
    }
}

/// Locate the privileged helper binary's absolute path.
///
/// In a Nix-installed layout, the GUI binary lives at `$out/bin/drivedock` and the
/// helper is installed out-of-band at `$out/libexec/drivedock/drivedock-mount-helper`
/// (see `nix/package.nix`) - deliberately not in `$out/bin`, since it must never be
/// run directly/unprivileged-usefully. We derive that path from our own
/// `current_exe()` at runtime, since the Nix store path (and thus the absolute
/// helper path) is only known at build time, not compile time.
///
/// For local/dev builds (`cargo build`/`cargo run`), Cargo places every `[[bin]]`
/// target as a sibling in the same `target/debug/`/`target/release/` directory - so
/// we fall back to looking for `drivedock-mount-helper` right next to the running
/// executable.
fn helper_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("failed to determine DriveDock's own exe path")?;
    let bin_dir = exe
        .parent()
        .ok_or_else(|| anyhow!("DriveDock exe path has no parent directory"))?;

    // Nix-installed layout: $out/bin/drivedock -> $out/libexec/drivedock/drivedock-mount-helper
    if let Some(prefix) = bin_dir.parent() {
        let candidate = prefix
            .join("libexec")
            .join("drivedock")
            .join("drivedock-mount-helper");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    // Dev/local build fallback: sibling of the current exe (target/debug/, target/release/).
    let candidate = bin_dir.join("drivedock-mount-helper");
    if candidate.is_file() {
        return Ok(candidate);
    }

    Err(anyhow!(
        "could not locate drivedock-mount-helper next to {} or under its libexec/ sibling",
        exe.display()
    ))
}

/// Run `argv`, feed it `stdin`, and wait for it to exit. Returns the exit code
/// (`None` if killed by a signal) and stderr.
async fn run_piped(argv: &[&OsStr], stdin: Vec<u8>) -> Result<(Option<i32>, Vec<u8>)> {
    let child = gio::Subprocess::newv(
        argv,
        gio::SubprocessFlags::STDIN_PIPE
            | gio::SubprocessFlags::STDOUT_PIPE
            | gio::SubprocessFlags::STDERR_PIPE,
    )?;

    let (_stdout, stderr) = child
        .communicate_future(Some(&glib::Bytes::from_owned(stdin)))
        .await?;

    let code = child.has_exited().then(|| child.exit_status());
    Ok((code, stderr.map(|b| b.to_vec()).unwrap_or_default()))
}

/// Spawn `pkexec <helper> <subcommand>`, write `request` as JSON to its stdin, and
/// wait for it to exit. Maps a non-zero exit or spawn failure to a clear error.
async fn run_helper(subcommand: &str, request: &MountRequest<'_>) -> Result<()> {
    let helper = helper_path()?;
    let payload = serde_json::to_vec(request).context("failed to serialize mount request")?;

    let argv = [
        OsStr::new("pkexec"),
        helper.as_os_str(),
        OsStr::new(subcommand),
    ];
    let (code, stderr) = run_piped(&argv, payload)
        .await
        .with_context(|| format!("failed to run pkexec {}", helper.display()))?;

    if code != Some(0) {
        return Err(anyhow!(
            "drivedock-mount-helper {subcommand} failed (exit {code:?}): {}",
            String::from_utf8_lossy(&stderr).trim()
        ));
    }

    Ok(())
}

/// Mount a network share as a real kernel `cifs`/`nfs` mount at `/mnt/<slug>`, via
/// the privileged helper.
pub async fn mount_share(share: &NetworkShare, creds: Option<Credentials>) -> Result<()> {
    let fs_type = fs_type_for_protocol(&share.protocol).ok_or_else(|| {
        anyhow!(
            "\"{}\" is a {} share - only SMB/CIFS and NFS shares can be docked system-wide",
            share.display_name,
            share.protocol
        )
    })?;
    let source = mount_source_from_uri(&share.uri)
        .ok_or_else(|| anyhow!("could not determine a mount source for {}", share.uri))?;
    let mount_point = mount_point_for(share);

    tracing::info!("Mounting network share {} at {mount_point}", share.uri);

    let request = MountRequest {
        share_name: &share.display_name,
        fs_type,
        source: &source,
        mount_point: &mount_point,
        options: "",
        username: creds.as_ref().map(|c| c.username.as_str()),
        password: creds.as_ref().map(|c| c.password.as_str()),
        domain: creds.as_ref().map(|c| c.domain.as_str()),
    };

    run_helper("mount", &request).await?;
    tracing::info!("Successfully mounted {} at {mount_point}", share.uri);
    Ok(())
}

/// Unmount a network share previously mounted via `mount_share`.
pub async fn unmount_share(share: &NetworkShare) -> Result<()> {
    let fs_type = fs_type_for_protocol(&share.protocol).unwrap_or("cifs");
    let source = mount_source_from_uri(&share.uri)
        .ok_or_else(|| anyhow!("could not determine a mount source for {}", share.uri))?;
    let mount_point = unmount_point(share);

    tracing::info!("Unmounting network share {} at {mount_point}", share.uri);

    let request = MountRequest {
        share_name: &share.display_name,
        fs_type,
        source: &source,
        mount_point: &mount_point,
        options: "",
        username: None,
        password: None,
        domain: None,
    };

    run_helper("unmount", &request).await?;
    tracing::info!("Successfully unmounted {}", share.uri);
    Ok(())
}

/// Toggle "permanently dock" for a network share: writes (or removes) a tagged
/// `/etc/fstab` entry via the privileged helper's `persist`/`unpersist`
/// subcommand. `_netdev` is always included by the helper, so the entry mounts
/// automatically at boot without any DriveDock-side re-mount machinery, and so are
/// `nosuid,nodev`. On NixOS,
/// also returns the `fileSystems` config-snippet guidance (mirroring
/// `dock::set_permanent_dock` for local drives), since `/etc/fstab` is regenerated
/// wholesale on every `nixos-rebuild`.
pub async fn set_persistent(
    share: &NetworkShare,
    creds: Option<Credentials>,
    enable: bool,
) -> Result<DockResult> {
    let fs_type = fs_type_for_protocol(&share.protocol).ok_or_else(|| {
        anyhow!(
            "\"{}\" is a {} share - only SMB/CIFS and NFS shares can be permanently docked",
            share.display_name,
            share.protocol
        )
    })?;
    let source = mount_source_from_uri(&share.uri)
        .ok_or_else(|| anyhow!("could not determine a mount source for {}", share.uri))?;
    let mount_point = mount_point_for(share);

    let request = MountRequest {
        share_name: &share.display_name,
        fs_type,
        source: &source,
        mount_point: &mount_point,
        options: "",
        username: creds.as_ref().map(|c| c.username.as_str()),
        password: creds.as_ref().map(|c| c.password.as_str()),
        domain: creds.as_ref().map(|c| c.domain.as_str()),
    };

    run_helper(if enable { "persist" } else { "unpersist" }, &request).await?;

    let message = dock::status_message(dock::detect_os(), enable, &mount_point, || {
        let slug = slugify(&share.display_name);
        let credentials_path = format!("/etc/drivedock/credentials/{slug}.cred");
        dock::nixos::network_config_snippet_message(
            &mount_point,
            &source,
            fs_type,
            &credentials_path,
        )
    });

    Ok(DockResult { message })
}

/// The user dismissed the credentials dialog, so the operation must not run.
#[derive(Debug)]
pub struct Cancelled;

/// The credentials to run an operation on a share with. `ask` is awaited only when
/// they are `needed`; `Ok(None)` means they are not.
pub async fn credentials_for(
    needed: bool,
    ask: impl Future<Output = Result<Credentials, Cancelled>>,
) -> Result<Option<Credentials>, Cancelled> {
    if !needed {
        return Ok(None);
    }
    ask.await.map(Some)
}

/// Present a minimal credential-collection dialog (username/domain/password) and
/// asynchronously return what the user entered.
///
/// Reuses the same `AdwAlertDialog` + `PasswordEntryRow` layout as the removed
/// `interactive_mount_operation()` (GVfs `ask-password` handler), but returns plain
/// Rust strings instead of answering a `gio::MountOperation` signal - the privileged
/// helper (not GVfs) performs the actual mount.
pub async fn collect_credentials(
    parent: Option<&gtk::Window>,
) -> Result<Credentials, Cancelled> {
    use adw::prelude::*;
    use futures::channel::oneshot;

    let (tx, rx) = oneshot::channel::<Option<Credentials>>();
    let tx = std::cell::RefCell::new(Some(tx));

    let dialog = adw::AlertDialog::builder()
        .heading("Authentication Required")
        .body("Enter credentials to mount this network share.")
        .build();

    let content_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(12)
        .build();

    let username_row = adw::EntryRow::builder().title("Username").build();
    let domain_row = adw::EntryRow::builder().title("Domain").build();
    let password_row = adw::PasswordEntryRow::builder().title("Password").build();
    content_box.append(&username_row);
    content_box.append(&domain_row);
    content_box.append(&password_row);

    dialog.set_extra_child(Some(&content_box));
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("connect", "Connect");
    dialog.set_default_response(Some("connect"));
    dialog.set_response_appearance("connect", adw::ResponseAppearance::Suggested);

    let username_row_c = username_row.clone();
    let domain_row_c = domain_row.clone();
    let password_row_c = password_row.clone();

    dialog.connect_response(None, move |dialog, response| {
        let result = if response == "connect" {
            Some(Credentials {
                username: username_row_c.text().to_string(),
                domain: domain_row_c.text().to_string(),
                password: password_row_c.text().to_string(),
            })
        } else {
            None
        };
        if let Some(tx) = tx.borrow_mut().take() {
            let _ = tx.send(result);
        }
        dialog.close();
    });

    if let Some(parent) = parent {
        dialog.present(Some(parent));
    } else {
        dialog.present(gtk::Window::NONE);
    }

    rx.await.ok().flatten().ok_or(Cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    fn sh(script: &str) -> [&OsStr; 3] {
        [OsStr::new("sh"), OsStr::new("-c"), OsStr::new(script)]
    }

    #[test]
    fn test_run_piped_keeps_main_loop_running() {
        let context = glib::MainContext::new();
        let ticked = Rc::new(Cell::new(false));
        let ticked_in_loop = ticked.clone();

        let ticked_before_exit = context.block_on(async {
            glib::spawn_future_local(async move {
                glib::timeout_future(Duration::from_millis(20)).await;
                ticked_in_loop.set(true);
            });
            run_piped(&sh("sleep 0.5"), Vec::new()).await.unwrap();
            ticked.get()
        });

        assert!(ticked_before_exit, "main loop was blocked by the child");
    }

    #[test]
    fn test_run_piped_feeds_stdin_and_reports_failure() {
        let (code, stderr) = glib::MainContext::new()
            .block_on(run_piped(&sh("cat >&2; exit 3"), b"request".to_vec()))
            .unwrap();

        assert_eq!(code, Some(3));
        assert_eq!(stderr, b"request");
    }

    #[test]
    fn test_run_piped_reports_no_exit_code_when_signalled() {
        let (code, _) = glib::MainContext::new()
            .block_on(run_piped(&sh("kill -KILL $$"), Vec::new()))
            .unwrap();

        assert_eq!(code, None);
    }

    #[test]
    fn test_cancelling_the_credentials_dialog_is_not_a_guest_mount() {
        let for_answer = |needed, answer: Result<Credentials, Cancelled>| {
            glib::MainContext::new().block_on(credentials_for(needed, async { answer }))
        };
        let entered = Credentials {
            username: "ana".to_string(),
            ..Default::default()
        };

        assert!(matches!(for_answer(true, Err(Cancelled)), Err(Cancelled)));
        assert!(matches!(for_answer(true, Ok(entered)), Ok(Some(c)) if c.username == "ana"));
        assert!(matches!(for_answer(false, Err(Cancelled)), Ok(None)), "never asked");
    }

    #[test]
    fn test_slugify() {
        assert_eq!(slugify("Media Fileserver"), "mediafileserver");
        assert_eq!(slugify("media-fileserver"), "media-fileserver");
    }

    #[test]
    fn test_fs_type_for_protocol() {
        assert_eq!(fs_type_for_protocol("SMB"), Some("cifs"));
        assert_eq!(fs_type_for_protocol("NFS"), Some("nfs"));
        assert_eq!(fs_type_for_protocol("WebDAV"), None);
    }

    #[test]
    fn test_is_persisted_matches_only_the_share_own_tagged_line() {
        let fstab = "UUID=1234 / ext4 defaults 0 1\n\
             //fileserver/media2 /mnt/media2 cifs _netdev 0 0  # drivedock:media2\n\
             #//fileserver/old /mnt/old cifs _netdev 0 0  # drivedock:old\n\
             //fileserver/tv /mnt/tvshows cifs _netdev 0 0  # drivedock:tvshows  \n";

        assert!(is_persisted(fstab, "TV Shows"));
        assert!(is_persisted(fstab, "media2"));
        assert!(!is_persisted(fstab, "media"), "prefix of another slug");
        assert!(!is_persisted(fstab, "old"), "commented-out entry");
        assert!(!is_persisted(fstab, "music"));
    }

    #[test]
    fn test_connecting_leaves_docked_and_clashing_shares_alone() {
        let share = |address| crate::network::share_from_address(address).unwrap();
        let proc_mounts = "//nas1/media /mnt/media cifs rw 0 0\n\
             //nas1/tv /srv/tv cifs rw 0 0\n";
        let fstab = "//nas1/My\\040Music /mnt/mymusic cifs _netdev 0 0  # drivedock:mymusic\n";
        let check = |address| check_connect(&share(address), proc_mounts, fstab);

        assert_eq!(check("smb://nas1/media"), Connect::DockedAt("/mnt/media".into()));
        assert_eq!(check("smb://nas1/tv"), Connect::DockedAt("/srv/tv".into()));
        assert_eq!(check("smb://nas2/media"), Connect::NameTaken("//nas1/media".into()));
        assert_eq!(check("smb://nas2/My Music"), Connect::NameTaken("//nas1/My Music".into()));
        assert_eq!(check("smb://nas1/My Music"), Connect::Dock);
        assert_eq!(check("smb://nas2/films"), Connect::Dock);
    }

    #[test]
    fn test_connecting_sees_every_use_of_the_mount_point() {
        let share = crate::network::share_from_address("smb://nas/media").unwrap();
        let taken = |source: &str| Connect::NameTaken(source.into());
        let local = "/dev/sdb1 /mnt/media ext4 rw 0 0\n";
        assert_eq!(check_connect(&share, local, ""), taken("/dev/sdb1"));
        let untagged = "UUID=12 /mnt/media/ ext4 defaults 0 2\n";
        assert_eq!(check_connect(&share, "", untagged), taken("UUID=12"));
        // systemd's automount placeholder; the share's own fstab line is what counts.
        let automount = "systemd-1 /mnt/media autofs rw 0 0\n";
        let own = "//nas/media /mnt/media cifs x-systemd.automount 0 0\n";
        assert_eq!(check_connect(&share, automount, own), Connect::Dock);
    }

    #[test]
    fn test_connecting_reuses_the_name_a_share_already_has() {
        let name = |proc_mounts, fstab| {
            let mut share = crate::network::share_from_address("smb://nas/My Share").unwrap();
            adopt_name(&mut share, proc_mounts, fstab);
            share.display_name
        };
        let fstab = "//nas/My\\040Share /mnt/backups cifs _netdev 0 0  # drivedock:backups\n";
        let mounted = "//nas/My\\040Share /mnt/team cifs rw 0 0\n";
        assert_eq!(name("", fstab), "backups");
        assert_eq!(name(mounted, fstab), "backups");
        assert_eq!(name(mounted, ""), "team");
        // Not a place DriveDock can name, and another share's entry.
        assert_eq!(name("//nas/My\\040Share /srv/team cifs rw 0 0\n", ""), "My Share");
        assert_eq!(name("", "//nas/other /mnt/x cifs _netdev 0 0  # drivedock:x\n"), "My Share");
    }

    #[test]
    fn test_undock_targets_where_the_share_is_mounted() {
        let mut share = crate::network::share_from_address("smb://nas/media").unwrap();
        assert_eq!(unmount_point(&share), "/mnt/media");
        share.mount_point = Some("/mnt/mediaonnas".into());
        assert_eq!(unmount_point(&share), "/mnt/mediaonnas");
    }

    #[test]
    fn test_mount_point_for() {
        let share = NetworkShare {
            display_name: "Media Fileserver".to_string(),
            uri: "smb://fileserver/media".to_string(),
            protocol: "SMB".to_string(),
            mount_point: None,
            persisted: false,
        };
        assert_eq!(mount_point_for(&share), "/mnt/mediafileserver");
    }
}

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
use std::path::PathBuf;

use crate::dock::{self, DockResult};
use crate::mount_table::read_proc_mounts;
use crate::network::discover::{mount_source_from_uri, network_mount_point, NetworkShare};
use crate::share_name::{name_hash, slugify, same_source, source_using_slug};

/// Credentials collected from the user for a share that requires authentication.
/// Plain Rust strings - not tied to a `gio::MountOperation` signal (GVfs is no
/// longer performing the mount).
#[derive(Debug, Clone, Default)]
pub struct Credentials {
    pub username: String,
    pub password: String,
    pub domain: String,
}

/// What the user chose for how a share is mounted: two checkboxes, no free text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShareOptions {
    /// Mount read-only (`ro`).
    pub read_only: bool,
    /// Make the files belong to the current user (`uid=`/`gid=`). CIFS only: NFS takes
    /// ownership from the server.
    pub as_me: bool,
}

impl ShareOptions {
    /// Whether "as my user" means anything for `fs_type`.
    pub fn offers_as_me(fs_type: &str) -> bool {
        fs_type == "cifs"
    }

    /// The `-o` string for the helper's `options` field.
    pub fn mount_options(self, fs_type: &str, uid: u32, gid: u32) -> String {
        let mut opts = Vec::new();
        if self.read_only {
            opts.push("ro".to_string());
        }
        if self.as_me && Self::offers_as_me(fs_type) {
            opts.push(format!("uid={uid}"));
            opts.push(format!("gid={gid}"));
        }
        opts.join(",")
    }

    /// The options `mount_point` is mounted with in `proc_mounts`, as far as they are
    /// these two. Used to keep them when a docked share is made permanent.
    pub fn from_proc_mounts(proc_mounts: &str, mount_point: &str, uid: u32) -> Self {
        let options = proc_mounts
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let (dir, options) = (fields.nth(1)?, fields.nth(1)?);
                (dir == mount_point).then_some(options)
            })
            .last()
            .unwrap_or_default();
        let has = |wanted: &str| options.split(',').any(|o| o == wanted);
        Self {
            read_only: has("ro"),
            as_me: has(&format!("uid={uid}")),
        }
    }

    /// The options of `mount_point` as mounted now, or none if it cannot be read.
    fn of_mounted(mount_point: &str) -> Result<Self> {
        let proc_mounts = read_proc_mounts().context("failed to read /proc/mounts")?;
        Ok(Self::from_proc_mounts(&proc_mounts, mount_point, current_ids().0))
    }
}

/// The real user and group ids of this process.
fn current_ids() -> (u32, u32) {
    // SAFETY: getuid and getgid take no arguments and cannot fail.
    unsafe { (libc::getuid(), libc::getgid()) }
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

/// `fs_type_for_protocol` for `share`, or an error saying it cannot be `action`.
fn require_fs_type(share: &NetworkShare, action: &str) -> Result<&'static str> {
    fs_type_for_protocol(&share.protocol).ok_or_else(|| {
        anyhow!(
            "\"{}\" is a {} share - only SMB/CIFS and NFS shares can be {action}",
            share.display_name,
            share.protocol
        )
    })
}

/// The slug of DriveDock's fstab entry for `source`, if it has one.
fn tagged_slug(fstab: &str, source: &str) -> Option<String> {
    fstab.lines().map(str::trim).find_map(|line| {
        let (entry, slug) = line.split_once("# drivedock:")?;
        let field = entry.split_ascii_whitespace().next()?;
        (!line.starts_with('#') && same_source(&field.replace("\\040", " "), source)).then(|| slug.to_string())
    })
}

/// Whether `fstab` holds the helper's tagged entry for `share`'s source.
pub(crate) fn is_persisted(fstab: &str, share: &NetworkShare) -> bool {
    mount_source_from_uri(&share.uri).is_some_and(|source| tagged_slug(fstab, &source).is_some())
}

/// The host part of a mount source (`//host/share` or `host:/export`).
fn source_host(source: &str) -> &str {
    match source.strip_prefix("//") {
        Some(rest) => rest.split('/').next().unwrap_or_default(),
        None => source.split_once(":/").map_or("", |(host, _)| host),
    }
}

/// The name `share`'s mount point, credentials file and fstab tag are made from. A share
/// DriveDock has docked already keeps its name: the slug of its fstab entry, or else the
/// `/mnt` directory it is mounted on. A new one is named after its display name, plus
/// its host if another source uses that, plus a hash of its source if that is used too.
fn resolve_slug(share: &NetworkShare, proc_mounts: &str, fstab: &str) -> String {
    let base = match slugify(&share.display_name) {
        slug if slug.is_empty() => "share".to_string(),
        slug => slug,
    };
    let Some(source) = mount_source_from_uri(&share.uri) else {
        return base;
    };
    let valid = |name: &String| !name.is_empty() && slugify(name) == *name;
    let mounted = || {
        let dir = network_mount_point(proc_mounts, &share.uri)?;
        Some(dir.strip_prefix("/mnt").ok()?.to_str()?.to_string())
    };
    if let Some(slug) = tagged_slug(fstab, &source).into_iter().chain(mounted()).find(valid) {
        return slug;
    }

    let free = |slug: &str| {
        source_using_slug(proc_mounts, fstab, slug, &format!("/mnt/{slug}"), &source).is_none()
    };
    let host = slugify(source_host(&source));
    let with_host = (!host.is_empty()).then(|| format!("{base}-{host}"));
    std::iter::once(base.clone())
        .chain(with_host)
        .find(|slug| free(slug))
        .unwrap_or_else(|| format!("{base}-{:016x}", name_hash(&source)))
}

/// `resolve_slug` against the running system.
fn share_slug(share: &NetworkShare) -> Result<String> {
    let proc_mounts = read_proc_mounts().context("failed to read /proc/mounts")?;
    Ok(resolve_slug(share, &proc_mounts, &read_fstab()?))
}

fn read_fstab() -> Result<String> {
    match std::fs::read_to_string("/etc/fstab") {
        Ok(fstab) => Ok(fstab),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).context("failed to read /etc/fstab"),
    }
}

fn mount_point_for_slug(slug: &str) -> String {
    format!("/mnt/{slug}")
}

/// What connecting to a typed share should do.
#[derive(Debug, PartialEq, Eq)]
pub enum Connect {
    Dock,
    DockedAt(PathBuf),
}

/// Decide from `/proc/mounts` contents what connecting to `share` should do.
fn check_connect(share: &NetworkShare, proc_mounts: &str) -> Connect {
    match network_mount_point(proc_mounts, &share.uri) {
        Some(dir) => Connect::DockedAt(dir),
        None => Connect::Dock,
    }
}

/// `check_connect` against the running system.
pub fn connect_check(share: &NetworkShare) -> Result<Connect> {
    let proc_mounts = read_proc_mounts().context("failed to read /proc/mounts")?;
    Ok(check_connect(share, &proc_mounts))
}

/// The directory to undock `share` from: where it is mounted, which is not
/// `/mnt/<slug>` if it was docked under another name.
fn unmount_point(share: &NetworkShare, slug: &str) -> String {
    match &share.mount_point {
        Some(dir) => dir.display().to_string(),
        None => mount_point_for_slug(slug),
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
/// (`None` if killed by a signal), stdout and stderr.
async fn run_piped(argv: &[&OsStr], stdin: Vec<u8>) -> Result<(Option<i32>, Vec<u8>, Vec<u8>)> {
    let child = gio::Subprocess::newv(
        argv,
        gio::SubprocessFlags::STDIN_PIPE
            | gio::SubprocessFlags::STDOUT_PIPE
            | gio::SubprocessFlags::STDERR_PIPE,
    )?;

    let (stdout, stderr) = child
        .communicate_future(Some(&glib::Bytes::from_owned(stdin)))
        .await?;

    let code = child.has_exited().then(|| child.exit_status());
    Ok((
        code,
        stdout.map(|b| b.to_vec()).unwrap_or_default(),
        stderr.map(|b| b.to_vec()).unwrap_or_default(),
    ))
}

/// Join a failed command's stderr and stdout (each trimmed, empty ones dropped)
/// into one message; some tools write their diagnostics to stdout.
fn failure_output(stdout: &[u8], stderr: &[u8]) -> String {
    [stderr, stdout]
        .iter()
        .map(|b| String::from_utf8_lossy(b).trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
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
    let (code, stdout, stderr) = run_piped(&argv, payload)
        .await
        .with_context(|| format!("failed to run pkexec {}", helper.display()))?;

    if code != Some(0) {
        return Err(anyhow!(
            "drivedock-mount-helper {subcommand} failed (exit {code:?}): {}",
            failure_output(&stdout, &stderr)
        ));
    }

    Ok(())
}

/// Mount a network share as a real kernel `cifs`/`nfs` mount at `/mnt/<slug>`, via
/// the privileged helper.
pub async fn mount_share(
    share: &NetworkShare,
    creds: Option<Credentials>,
    chosen: ShareOptions,
) -> Result<()> {
    let fs_type = require_fs_type(share, "docked system-wide")?;
    let source = mount_source_from_uri(&share.uri)
        .ok_or_else(|| anyhow!("could not determine a mount source for {}", share.uri))?;
    let slug = share_slug(share)?;
    let mount_point = mount_point_for_slug(&slug);

    tracing::info!("Mounting network share {} at {mount_point}", share.uri);
    let (uid, gid) = current_ids();
    let options = chosen.mount_options(fs_type, uid, gid);

    let request = MountRequest {
        share_name: &slug,
        fs_type,
        source: &source,
        mount_point: &mount_point,
        options: &options,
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
    let fs_type = require_fs_type(share, "undocked")?;
    let source = mount_source_from_uri(&share.uri)
        .ok_or_else(|| anyhow!("could not determine a mount source for {}", share.uri))?;
    let slug = share_slug(share)?;
    let mount_point = unmount_point(share, &slug);

    tracing::info!("Unmounting network share {} at {mount_point}", share.uri);

    let request = MountRequest {
        share_name: &slug,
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
/// `system::set_permanent` for local drives), since `/etc/fstab` is regenerated
/// wholesale on every `nixos-rebuild`.
pub async fn set_persistent(
    share: &NetworkShare,
    creds: Option<Credentials>,
    enable: bool,
    chosen: ShareOptions,
) -> Result<DockResult> {
    let fs_type = require_fs_type(share, "permanently docked")?;
    let source = mount_source_from_uri(&share.uri)
        .ok_or_else(|| anyhow!("could not determine a mount source for {}", share.uri))?;
    let slug = share_slug(share)?;
    let mount_point = mount_point_for_slug(&slug);

    // A docked share keeps the options it is mounted with; an undocked one takes the
    // ones chosen.
    let chosen = match &share.mount_point {
        Some(dir) => ShareOptions::of_mounted(&dir.display().to_string())?,
        None => chosen,
    };
    let (uid, gid) = current_ids();
    let options = chosen.mount_options(fs_type, uid, gid);
    let creds_given = creds.is_some();
    let request = MountRequest {
        share_name: &slug,
        fs_type,
        source: &source,
        mount_point: &mount_point,
        options: &options,
        username: creds.as_ref().map(|c| c.username.as_str()),
        password: creds.as_ref().map(|c| c.password.as_str()),
        domain: creds.as_ref().map(|c| c.domain.as_str()),
    };

    run_helper(if enable { "persist" } else { "unpersist" }, &request).await?;

    let message = dock::status_message(dock::detect_os(), enable, &mount_point, || {
        // Only a share mounted with credentials has a file; NFS gets none.
        let credentials_path =
            creds_given.then(|| format!("/etc/drivedock/credentials/{slug}.cred"));
        dock::nixos::network_config_snippet_message(
            &mount_point,
            &source,
            fs_type,
            credentials_path.as_deref(),
            &options,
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
    fn test_share_options_map_to_mount_options() {
        let opts = |read_only, as_me, fs| ShareOptions { read_only, as_me }.mount_options(fs, 1000, 100);
        assert_eq!(opts(false, false, "cifs"), "");
        assert_eq!(opts(true, false, "cifs"), "ro");
        assert_eq!(opts(false, true, "cifs"), "uid=1000,gid=100");
        assert_eq!(opts(true, true, "cifs"), "ro,uid=1000,gid=100");
        // NFS rejects uid=/gid=.
        assert_eq!(opts(true, true, "nfs"), "ro");
        assert_eq!(opts(false, true, "nfs"), "");
    }

    #[test]
    fn test_share_options_are_read_back_from_proc_mounts() {
        let mounts = "//nas/a /mnt/a cifs ro,relatime,uid=1000,gid=100 0 0\n\
                      //nas/b /mnt/b cifs rw,relatime,uid=0,gid=0 0 0\n";
        let read = |dir| ShareOptions::from_proc_mounts(mounts, dir, 1000);
        assert_eq!(read("/mnt/a"), ShareOptions { read_only: true, as_me: true });
        assert_eq!(read("/mnt/b"), ShareOptions::default());
        assert_eq!(read("/mnt/none"), ShareOptions::default());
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
        let (code, _, stderr) = glib::MainContext::new()
            .block_on(run_piped(&sh("cat >&2; exit 3"), b"request".to_vec()))
            .unwrap();

        assert_eq!(code, Some(3));
        assert_eq!(stderr, b"request");
    }

    #[test]
    fn test_run_piped_captures_stdout() {
        let (_, stdout, stderr) = glib::MainContext::new()
            .block_on(run_piped(&sh("echo out; echo err >&2; exit 1"), Vec::new()))
            .unwrap();

        assert_eq!(stdout, b"out\n");
        assert_eq!(stderr, b"err\n");
    }

    #[test]
    fn test_failure_output_joins_stderr_and_stdout() {
        assert_eq!(failure_output(b"out\n", b"err\n"), "err\nout");
        assert_eq!(failure_output(b"out\n", b""), "out");
        assert_eq!(failure_output(b"", b" err "), "err");
        assert_eq!(failure_output(b"", b""), "");
    }

    #[test]
    fn test_run_piped_reports_no_exit_code_when_signalled() {
        let (code, _, _) = glib::MainContext::new()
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
    fn test_fs_type_for_protocol() {
        assert_eq!(fs_type_for_protocol("SMB"), Some("cifs"));
        assert_eq!(fs_type_for_protocol("NFS"), Some("nfs"));
        assert_eq!(fs_type_for_protocol("WebDAV"), None);
    }

    #[test]
    fn test_unmount_share_rejects_an_unsupported_protocol() {
        // A `dav://` URI has no mount source, so this can never reach `pkexec`.
        let share = NetworkShare {
            display_name: "files".to_string(),
            uri: "dav://nas/files".to_string(),
            protocol: "WebDAV".to_string(),
            mount_point: None,
            persisted: false,
        };
        let error = glib::MainContext::new()
            .block_on(unmount_share(&share))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "\"files\" is a WebDAV share - only SMB/CIFS and NFS shares can be undocked"
        );
    }

    fn share(address: &str) -> NetworkShare {
        crate::network::share_from_address(address).unwrap()
    }

    #[test]
    fn test_is_persisted_ignores_host_case() {
        let fstab = "//fileserver/tv /mnt/tv cifs _netdev 0 0  # drivedock:tv\n";
        assert!(is_persisted(fstab, &share("smb://FileServer/TV")));
    }

    #[test]
    fn test_is_persisted_matches_the_share_own_tagged_line() {
        let fstab = "UUID=1234 / ext4 defaults 0 1\n\
             //fileserver/media2 /mnt/media2 cifs _netdev 0 0  # drivedock:media2\n\
             #//fileserver/old /mnt/old cifs _netdev 0 0  # drivedock:old\n\
             //fileserver/tv /mnt/tvshows cifs _netdev 0 0  # drivedock:tvshows  \n";

        assert!(is_persisted(fstab, &share("smb://fileserver/tv")));
        assert!(is_persisted(fstab, &share("smb://fileserver/media2")));
        assert!(!is_persisted(fstab, &share("smb://fileserver/media")), "prefix of another slug");
        assert!(!is_persisted(fstab, &share("smb://fileserver/old")), "commented-out entry");
        assert!(!is_persisted(fstab, &share("smb://other/tv")), "same name, other server");
    }

    #[test]
    fn test_connecting_leaves_docked_shares_alone() {
        let proc_mounts = "//nas1/media /mnt/media cifs rw 0 0\n//nas1/tv /srv/tv cifs rw 0 0\n";
        let check = |address| check_connect(&share(address), proc_mounts);

        assert_eq!(check("smb://nas1/media"), Connect::DockedAt("/mnt/media".into()));
        assert_eq!(check("smb://nas1/tv"), Connect::DockedAt("/srv/tv".into()));
        assert_eq!(check("smb://nas2/media"), Connect::Dock);
    }

    #[test]
    fn test_same_named_shares_get_different_slugs() {
        let proc_mounts = "//nas1/media /mnt/media cifs rw 0 0\n";
        let fstab = "//nas1/tv /mnt/tv cifs _netdev 0 0  # drivedock:tv\n";
        let slug = |address, proc_mounts, fstab| resolve_slug(&share(address), proc_mounts, fstab);

        assert_eq!(slug("smb://nas2/films", "", ""), "films");
        assert_eq!(slug("smb://nas2/media", proc_mounts, fstab), "media-nas2");
        assert_eq!(slug("smb://nas2/tv", "", fstab), "tv-nas2", "fstab tag");
        assert_eq!(slug("nfs://nas2/export/media", proc_mounts, ""), "media-nas2");
        // The host's slug is taken too.
        let both = "//nas1/media /mnt/media cifs rw 0 0\n//x/y /mnt/media-nas2 cifs rw 0 0\n";
        let hashed = slug("smb://nas2/media", both, "");
        assert!(hashed.starts_with("media-") && hashed.len() == "media-".len() + 16, "{hashed}");
        assert_eq!(hashed, slug("smb://nas2/media", both, ""), "stable");
        // A local disk uses the name as well.
        assert_eq!(slug("smb://nas/media", "/dev/sdb1 /mnt/media ext4 rw 0 0\n", ""), "media-nas");
        // No ASCII name at all.
        assert!(slug("smb://nas/!!!", "", "").starts_with("share-"));
    }

    #[test]
    fn test_a_docked_share_keeps_its_slug() {
        let fstab = "//nas/My\\040Share /mnt/backups cifs _netdev 0 0  # drivedock:backups\n";
        let mounted = "//nas/My\\040Share /mnt/team cifs rw 0 0\n";
        let slug = |proc_mounts, fstab| resolve_slug(&share("smb://nas/My Share"), proc_mounts, fstab);
        assert_eq!(slug("", fstab), "backups");
        assert_eq!(slug(mounted, fstab), "backups");
        assert_eq!(slug(mounted, ""), "team");
        // Not a place DriveDock can name, and another share's entry.
        assert_eq!(slug("//nas/My\\040Share /srv/team cifs rw 0 0\n", ""), "myshare");
        assert_eq!(slug("", "//nas/other /mnt/x cifs _netdev 0 0  # drivedock:x\n"), "myshare");
    }

    #[test]
    fn test_undock_targets_where_the_share_is_mounted() {
        let mut share = share("smb://nas/media");
        assert_eq!(unmount_point(&share, "media-nas"), "/mnt/media-nas");
        share.mount_point = Some("/mnt/mediaonnas".into());
        assert_eq!(unmount_point(&share, "media-nas"), "/mnt/mediaonnas");
    }

    #[test]
    fn test_source_host() {
        assert_eq!(source_host("//nas.local/media"), "nas.local");
        assert_eq!(source_host("nas:/export/a"), "nas");
        assert_eq!(source_host("[fe80::1]:/srv"), "[fe80::1]");
    }
}

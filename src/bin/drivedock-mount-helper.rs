//! DriveDock's privileged mount helper.
//!
//! Invoked exclusively as `pkexec <libexec-path>/drivedock-mount-helper <subcommand>`
//! by the unprivileged GUI process (`crate::network::mount`). Root-executed
//! only via Polkit - kept deliberately minimal (no GTK/gio/glib dependency at all) to
//! keep the privileged attack surface small and auditable.
//!
//! Request contract: a single JSON object on stdin (never argv/env - both are
//! visible to other local users via `/proc/<pid>/cmdline`/`environ`; stdin is not).
//! See `Request` below for the exact shape.
//!
//! Subcommands:
//! - `mount`: mkdir -p the mount point, write a 0600 root:root credentials file if
//!   credentials are present (blank ones keep a saved file and mount with it), then
//!   `mount.cifs`/`mount.nfs` (idempotent: no-op if already mounted per `/proc/mounts`).
//!   A successful mount deletes the credentials file (the kernel no longer needs it), and
//!   a failed one a file it wrote, both unless `/etc/fstab` uses it.
//! - `unmount`: `umount` the mount point (idempotent: no-op if not mounted), then
//!   delete its credentials file unless `/etc/fstab` uses it.
//! - `persist`: write the credentials file if credentials are present, then an
//!   idempotent `/etc/fstab` read-modify-write (flock + atomic rename), appending a
//!   `# drivedock:<slug>`-tagged line.
//! - `unpersist`: inverse of `persist`; also deletes the credentials file.
//!
//! All decision logic (fstab line generation/matching, the
//! `/proc/mounts` idempotency check) is implemented as pure functions, unit-tested
//! below, as is the locked rewrite (against temporary files). The privileged I/O
//! itself (mkdir, file writes as root, `mount(2)` via `mount.cifs`/`mount.nfs`)
//! cannot be exercised via `cargo test` (needs root + a real mountable target) -
//! this is a documented testing boundary, not a defect.

#[path = "../mount_table.rs"]
mod mount_table;
#[path = "../share_name.rs"]
mod share_name;

use mount_table::{network_mounts, read_proc_mounts};
use serde::Deserialize;
use share_name::{same_source, slugify, source_using_slug};
use std::ffi::OsStr;
use std::fs;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Hardcoded base directory for network-share mount points. `mount_point` in every
/// request must resolve to a direct child of this directory - never anything else -
/// to prevent an arbitrary-path root write via a compromised/buggy caller.
const MOUNT_BASE: &str = "/mnt";

/// Root-owned candidate directories searched (in order) for `mount.cifs`/`mount.nfs`/
/// `umount`, instead of the caller's inherited `$PATH` (which a local user could
/// influence).
const BIN_CANDIDATE_DIRS: &[&str] = &["/run/current-system/sw/bin", "/usr/sbin", "/sbin"];

const ALLOWED_FS_TYPES: &[&str] = &["cifs", "nfs", "nfs4"];

/// Added to every mount and fstab entry: the server is untrusted, and its setuid
/// binaries or device nodes could give a local user root. Not `noexec`, so that
/// programs on a share still run, as the user who starts them.
const FORCED_OPTIONS: &[&str] = &["nosuid", "nodev"];

const CREDENTIALS_DIR: &str = "/etc/drivedock/credentials";
const FSTAB_PATH: &str = "/etc/fstab";
/// Locked while rewriting fstab. fstab itself cannot be the lock, because each
/// rewrite replaces it with a new file. `/run` is writable by root only.
const FSTAB_LOCK_PATH: &str = "/run/drivedock-fstab.lock";
/// Held for a whole request, so that two requests cannot both find a slug free and then
/// share its mount point, credentials file or fstab tag. Not the fstab lock, which each
/// fstab rewrite takes inside it.
const OPERATION_LOCK_PATH: &str = "/run/drivedock-operation.lock";

#[derive(Debug, Deserialize)]
struct Request {
    share_name: String,
    fs_type: String,
    source: String,
    mount_point: String,
    #[serde(default)]
    options: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    domain: Option<String>,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("drivedock-mount-helper: error: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let subcommand = std::env::args()
        .nth(1)
        .ok_or_else(|| "usage: drivedock-mount-helper <mount|unmount|persist|unpersist>".to_string())?;

    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| format!("failed to read request from stdin: {e}"))?;
    let request: Request =
        serde_json::from_str(&input).map_err(|e| format!("invalid request JSON: {e}"))?;

    let slug = slugify(&request.share_name);
    if slug.is_empty() {
        return Err("share_name is empty".to_string());
    }
    validate_request(&request)?;
    if subcommand != "unmount" {
        // An unmount may name a share docked under another name (see
        // `mount_point_credentials`); every other subcommand derives files from the slug.
        check_mount_point_matches_slug(&request.mount_point, &slug)?;
    }
    let _operation = lock_exclusive(Path::new(OPERATION_LOCK_PATH))?;

    if matches!(subcommand.as_str(), "mount" | "persist") {
        let fstab = match fs::read_to_string(FSTAB_PATH) {
            Ok(fstab) => fstab,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("failed to read {FSTAB_PATH}: {e}")),
        };
        check_slug_free(&request, &slug, &proc_mounts()?, &fstab)?;
    }

    match subcommand.as_str() {
        "mount" => cmd_mount(&request, &slug),
        "unmount" => cmd_unmount(&request),
        "persist" => cmd_persist(&request, &slug),
        "unpersist" => cmd_unpersist(&request, &slug),
        other => Err(format!(
            "unknown subcommand '{other}' (expected mount|unmount|persist|unpersist)"
        )),
    }
}

// ---------------------------------------------------------------------------
// mount
// ---------------------------------------------------------------------------

fn cmd_mount(request: &Request, slug: &str) -> Result<(), String> {
    let mount_point = Path::new(&request.mount_point);

    // `mount_point` is string-validated by `validate_mount_point` (direct child of
    // `/mnt`, no `..`), not canonicalized before this `create_dir_all`. This is safe
    // under the current threat model - the caller is the unprivileged DriveDock GUI
    // (compromised/buggy, not an arbitrary local user), and `/mnt` is root-owned
    // `0755` by default, so no unprivileged process can plant a symlink there to
    // redirect this mkdir. This assumption would need revisiting if `/mnt` permissions
    // are ever loosened.
    fs::create_dir_all(mount_point)
        .map_err(|e| format!("failed to create mount point {}: {e}", mount_point.display()))?;

    // Blank credentials leave a saved file alone and mount with it (mount.cifs
    // without any credentials option would prompt for a root password instead of
    // going anonymous), so a later boot mount from fstab keeps working.
    let saved_path = credentials_path(slug);
    // No credentials in the request (every NFS mount) never uses a credentials file.
    let action = if has_credentials(request) {
        persist_credentials_action(request, saved_path.exists())
    } else {
        CredentialsAction::Omit
    };
    let cred_path = (action != CredentialsAction::Omit).then_some(saved_path);
    let write = action == CredentialsAction::Write;
    let mounted = mount_share(request, cred_path.as_deref(), write);
    finish_mount(mounted, cred_path.as_deref(), write, Path::new(FSTAB_PATH))
}

/// Clean up the credentials file once `mount_share` is done. After a successful mount the
/// kernel no longer needs it, so it is deleted unless an `/etc/fstab` entry uses it (which
/// needs it at boot); otherwise a password would stay on disk after a reboot or a manual
/// `umount`, with no Undock button to remove it. After a failed mount only a file this
/// request wrote is deleted; a saved one stays.
fn finish_mount(
    mounted: Result<(), String>,
    cred_path: Option<&Path>,
    written: bool,
    fstab_path: &Path,
) -> Result<(), String> {
    let cleanup = cred_path
        .filter(|_| mounted.is_ok() || written)
        .map_or(Ok(()), |path| remove_unused_credentials(fstab_path, path));
    match (mounted, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(cleanup)) => Err(format!("mounted, but {cleanup}")),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup)) => Err(format!("{error}; {cleanup}")),
    }
}

fn proc_mounts() -> Result<String, String> {
    read_proc_mounts().map_err(|e| format!("failed to read /proc/mounts: {e}"))
}

/// Mount the share with the credentials file at `cred_path`, if any, writing it first
/// when `write` is set (otherwise the saved file is used as is).
fn mount_share(request: &Request, cred_path: Option<&Path>, write: bool) -> Result<(), String> {
    if let (Some(cred_path), true) = (cred_path, write) {
        write_credentials_file(request, cred_path)?;
    }

    let mounts = proc_mounts()?;
    if is_mounted(&mounts, &request.mount_point, &request.source) {
        // Idempotent no-op.
        return Ok(());
    }

    let options = mount_options(&request.options, cred_path);

    let binary = match request.fs_type.as_str() {
        "cifs" => resolve_binary("mount.cifs")?,
        "nfs" | "nfs4" => resolve_binary("mount.nfs")?,
        other => return Err(format!("unsupported fs_type '{other}' (expected cifs|nfs|nfs4)")),
    };

    let mut cmd = Command::new(binary);
    cmd.arg(&request.source)
        .arg(&request.mount_point)
        .arg("-o")
        .arg(&options);

    let output = cmd
        .output()
        .map_err(|e| format!("failed to execute mount command: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "mount failed (exit {:?}): {}",
            output.status.code(),
            failure_output(&output)
        ));
    }

    Ok(())
}

/// A failed command's stderr and stdout (each trimmed, empty ones dropped),
/// joined; some tools write their diagnostics to stdout.
fn failure_output(output: &std::process::Output) -> String {
    [&output.stderr, &output.stdout]
        .iter()
        .map(|b| String::from_utf8_lossy(b).trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn credentials_path(slug: &str) -> PathBuf {
    PathBuf::from(CREDENTIALS_DIR).join(format!("{slug}.cred"))
}

fn write_credentials_file(request: &Request, path: &Path) -> Result<(), String> {
    fs::create_dir_all(CREDENTIALS_DIR)
        .map_err(|e| format!("failed to create {CREDENTIALS_DIR}: {e}"))?;

    let contents = format!(
        "username={}\npassword={}\ndomain={}\n",
        request.username.as_deref().unwrap_or(""),
        request.password.as_deref().unwrap_or(""),
        request.domain.as_deref().unwrap_or(""),
    );

    // Create the file with mode 0600 atomically at open() time (via O_CREAT's mode
    // argument) so it never exists in a world-readable state - fixing the prior
    // create-then-chmod race where the plaintext password was briefly writable to a
    // file at the process umask default (typically 0644). This helper only ever runs
    // as root (invoked exclusively via pkexec), so the file is already root:root by
    // virtue of the creating process's uid/gid - no separate chown is needed.
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    file.write_all(contents.as_bytes())
        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;

    Ok(())
}

/// Delete the credentials file at `cred_path` unless an entry of `fstab_path` uses it,
/// which would then need it at boot.
fn remove_unused_credentials(fstab_path: &Path, cred_path: &Path) -> Result<(), String> {
    let fstab = read_or_empty(fstab_path)?;
    if fstab_uses_credentials(&fstab, &cred_path.display().to_string()) {
        return Ok(());
    }
    remove_if_present(cred_path)
}

fn remove_if_present(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("failed to delete {}: {e}", path.display()))
        }
        _ => Ok(()),
    }
}

/// The contents of `path`, empty if there is no such file.
fn read_or_empty(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(contents),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("failed to read {}: {e}", path.display())),
    }
}

// ---------------------------------------------------------------------------
// unmount
// ---------------------------------------------------------------------------

fn cmd_unmount(request: &Request) -> Result<(), String> {
    unmount_share(request)?;
    let mounts = proc_mounts()?;
    if has_network_mount(&mounts, &request.mount_point) {
        // Another share is mounted there, and the file is that one's.
        return Ok(());
    }
    // The kernel does not need the file once mounted; only an fstab entry does.
    match mount_point_credentials(&request.mount_point) {
        Some(cred_path) => remove_unused_credentials(Path::new(FSTAB_PATH), &cred_path)
            .map_err(|e| format!("unmounted, but {e}")),
        None => Ok(()),
    }
}

/// The credentials file of the share mounted at `mount_point`, going by the directory
/// name: `mount` names both after the share's slug. The unmount request's `share_name`
/// may differ, if the share was docked under another name.
fn mount_point_credentials(mount_point: &str) -> Option<PathBuf> {
    let name = Path::new(mount_point).file_name()?.to_str()?;
    (slugify(name) == name).then(|| credentials_path(name))
}

fn unmount_share(request: &Request) -> Result<(), String> {
    let mounts = proc_mounts()?;
    if !is_mounted(&mounts, &request.mount_point, &request.source) {
        // Idempotent no-op.
        return Ok(());
    }

    let binary = resolve_binary("umount")?;
    let output = Command::new(binary)
        .arg(&request.mount_point)
        .output()
        .map_err(|e| format!("failed to execute umount: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "umount failed (exit {:?}): {}",
            output.status.code(),
            failure_output(&output)
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// persist / unpersist
// ---------------------------------------------------------------------------

fn cmd_persist(request: &Request, slug: &str) -> Result<(), String> {
    let cred_path = credentials_path(slug);
    let cred_path = match persist_credentials_action(request, cred_path.exists()) {
        CredentialsAction::Write => {
            write_credentials_file(request, &cred_path)?;
            Some(cred_path)
        }
        CredentialsAction::Reuse => Some(cred_path),
        CredentialsAction::Omit => None,
    };
    let cred_path = cred_path.map(|path| path.display().to_string());

    let new_line = build_fstab_line(
        &request.source,
        &request.mount_point,
        &request.fs_type,
        &request.options,
        cred_path.as_deref(),
        slug,
    );

    with_locked_fstab(|contents| {
        let stripped = strip_tagged_line(contents, slug);
        let mut updated = stripped;
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(&new_line);
        updated.push('\n');
        updated
    })
}

fn cmd_unpersist(_request: &Request, slug: &str) -> Result<(), String> {
    with_locked_fstab(|contents| strip_tagged_line(contents, slug))?;

    remove_if_present(&credentials_path(slug))
}

/// Run `transform` over `/etc/fstab` and replace the file with the result.
///
/// A symlinked `/etc/fstab` (NixOS: into the read-only `/etc/static`) is left alone:
/// replacing it would drop the link, and the next activation restores the generated file.
fn with_locked_fstab(transform: impl FnOnce(&str) -> String) -> Result<(), String> {
    if is_symlink(Path::new(FSTAB_PATH)) {
        return Ok(());
    }
    rewrite_locked(Path::new(FSTAB_PATH), Path::new(FSTAB_LOCK_PATH), transform)
}

/// Holding an exclusive `flock` on `lock_path`, read `path`, run `transform` over
/// its contents, and replace it atomically (temp file + `rename()`). The temp file
/// and then the directory are synced, so a crash leaves the old or the new file.
/// How long to wait for a lock before giving up, so that one stalled mount cannot hold
/// up every later request for good.
const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Take an exclusive `flock` on `lock_path`, held until the returned file is dropped.
/// Fails if another request holds it for longer than `LOCK_TIMEOUT`.
fn lock_exclusive(lock_path: &Path) -> Result<fs::File, String> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .open(lock_path)
        .map_err(|e| format!("failed to open {}: {e}", lock_path.display()))?;

    let start = std::time::Instant::now();
    loop {
        // SAFETY: the fd is valid and owned by `lock` for the duration of this call;
        // `flock` operates only on that fd.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(lock);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock {
            return Err(format!("failed to lock {}: {error}", lock_path.display()));
        }
        if start.elapsed() >= LOCK_TIMEOUT {
            return Err(format!(
                "another DriveDock operation is still running ({} is locked); try again later",
                lock_path.display()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

fn rewrite_locked(
    path: &Path,
    lock_path: &Path,
    transform: impl FnOnce(&str) -> String,
) -> Result<(), String> {
    let shown = path.display();
    let _lock = lock_exclusive(lock_path)?;

    if is_symlink(path) {
        return Err(format!("{shown} is a symlink; refusing to replace it"));
    }
    let contents = read_or_empty(path)?;
    let updated = transform(&contents);

    // The new file keeps the old file's mode, not the caller's umask (0644 if none).
    let mode = match fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o7777,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0o644,
        Err(e) => return Err(format!("failed to stat {shown}: {e}")),
    };

    let tmp_path = format!("{shown}.drivedock.tmp");
    fs::File::create(&tmp_path)
        .and_then(|mut tmp| {
            tmp.set_permissions(fs::Permissions::from_mode(mode))?;
            tmp.write_all(updated.as_bytes())?;
            tmp.sync_all()
        })
        .map_err(|e| format!("failed to write {tmp_path}: {e}"))?;
    fs::rename(&tmp_path, path).map_err(|e| format!("failed to replace {shown}: {e}"))?;

    let dir = path
        .parent()
        .ok_or_else(|| format!("{shown} has no parent directory"))?;
    fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| format!("failed to sync {}: {e}", dir.display()))?;

    // Lock is released implicitly when `lock` is dropped (closing the fd).
    Ok(())
}

// ---------------------------------------------------------------------------
// Pure, unit-tested logic
// ---------------------------------------------------------------------------

/// Check the request fields before any subcommand acts on them (`share_name` is
/// reduced by `slugify` instead). All fields are untrusted: they end up in `/etc/fstab`, the credentials file, or the argv of a
/// root-executed mount binary.
fn validate_request(request: &Request) -> Result<(), String> {
    validate_mount_point(&request.mount_point)
        .map_err(|e| format!("invalid mount_point: {e}"))?;
    if !ALLOWED_FS_TYPES.contains(&request.fs_type.as_str()) {
        return Err(format!(
            "unsupported fs_type {:?} (expected one of {ALLOWED_FS_TYPES:?})",
            request.fs_type
        ));
    }
    validate_source(&request.source, &request.fs_type)
        .map_err(|e| format!("invalid source: {e}"))?;
    validate_options(&request.options).map_err(|e| format!("invalid options: {e}"))?;
    // The credentials file is line-based, so a line break would add entries to it.
    for (name, value) in [
        ("username", &request.username),
        ("password", &request.password),
        ("domain", &request.domain),
    ] {
        if value.as_ref().is_some_and(|v| v.contains(['\n', '\r', '\0'])) {
            return Err(format!("invalid {name}: must not contain line breaks or NUL"));
        }
    }
    Ok(())
}

/// Require `mount_point` to be `/mnt/<slug>`, so the mount directory, credentials file
/// and fstab tag all name the same share.
fn check_mount_point_matches_slug(mount_point: &str, slug: &str) -> Result<(), String> {
    let expected = format!("{MOUNT_BASE}/{slug}");
    if mount_point == expected {
        Ok(())
    } else {
        Err(format!("mount_point must be {expected} for this share_name, not {mount_point}"))
    }
}

/// Refuse a request whose slug, mount point or fstab tag another source already uses:
/// it would replace that share's mount, credentials file or fstab entry.
fn check_slug_free(
    request: &Request,
    slug: &str,
    proc_mounts: &str,
    fstab: &str,
) -> Result<(), String> {
    // The credentials file and fstab tag are named after the slug, wherever the request
    // says to mount, so `/mnt/<slug>` counts as well.
    let default_mount_point = format!("{MOUNT_BASE}/{slug}");
    let other = [request.mount_point.as_str(), default_mount_point.as_str()]
        .into_iter()
        .find_map(|dir| source_using_slug(proc_mounts, fstab, slug, dir, &request.source));
    match other {
        Some(other) => Err(format!(
            "{} is already used by {other}; refusing to share it with {}",
            request.mount_point, request.source
        )),
        None => Ok(()),
    }
}

/// Validate that every comma-separated mount option is on the allow-list. Notably
/// absent: `credentials=` (the helper adds its own), `user`, `exec` and `suid`.
fn validate_options(options: &str) -> Result<(), String> {
    if options.is_empty() {
        return Ok(());
    }
    let digits = |v: &str, radix| !v.is_empty() && v.chars().all(|c| c.is_digit(radix));
    for option in options.split(',') {
        let allowed = match option.split_once('=') {
            None => ["ro", "rw", "_netdev", "nofail", "noauto", "soft", "hard"].contains(&option),
            Some(("uid" | "gid", value)) => digits(value, 10),
            Some(("file_mode" | "dir_mode", value)) => digits(value, 8),
            Some(("vers", value)) => {
                !value.is_empty() && value.chars().all(|c| c.is_ascii_digit() || c == '.')
            }
            Some(_) => false,
        };
        if !allowed {
            return Err(format!("option {option:?} is not allowed"));
        }
    }
    Ok(())
}

/// Validate that `source` is a single fstab field of the form `fs_type` expects:
/// `//host/share` for CIFS, `host:/export` for NFS. The shape check also stops a
/// leading `-` from being read as a flag by the mount binary. The share path may hold
/// spaces (fstab splits only on the ASCII one, which `build_fstab_line` escapes), the
/// host may not. Control characters and `\`, which introduces fstab escapes, are
/// rejected.
fn validate_source(source: &str, fs_type: &str) -> Result<(), String> {
    if source.chars().any(|c| c.is_control() || c == '\\') {
        return Err("must not contain control characters or '\\'".to_string());
    }
    // mount.cifs pastes the share path into its comma-separated option string, so a
    // comma there would add options that bypass the allow-list.
    if fs_type == "cifs" && source.contains(',') {
        return Err("cifs source must not contain ','".to_string());
    }

    let host = if fs_type == "cifs" {
        source
            .strip_prefix("//")
            .and_then(|rest| rest.split('/').next())
    } else {
        source.split_once(":/").map(|(host, _)| host)
    };
    match host {
        Some(host)
            if !host.is_empty() && !host.starts_with(['-', '/', '#']) && !host.contains(char::is_whitespace) =>
        {
            Ok(())
        }
        _ => Err("expected //host/share (cifs) or host:/export (nfs)".to_string()),
    }
}

/// Validate that `mount_point` is a direct child of `/mnt/`, with no `..`
/// components and no symlink-style tricks reachable via the path string itself.
/// Rejects anything not of the form `/mnt/<single-segment>`.
fn validate_mount_point(mount_point: &str) -> Result<(), String> {
    let path = Path::new(mount_point);
    if !path.is_absolute() {
        return Err("mount_point must be an absolute path".to_string());
    }

    let base = Path::new(MOUNT_BASE);
    let relative = path
        .strip_prefix(base)
        .map_err(|_| format!("mount_point must be a child of {MOUNT_BASE}"))?;

    let mut components = relative.components();
    let Some(first) = components.next() else {
        return Err(format!("mount_point must not be {MOUNT_BASE} itself"));
    };
    if components.next().is_some() {
        return Err(format!(
            "mount_point must be a direct child of {MOUNT_BASE} (no nested paths)"
        ));
    }

    use std::path::Component;
    match first {
        Component::Normal(segment) => {
            if segment == OsStr::new("..") || segment.to_string_lossy().contains("..") {
                return Err("mount_point must not contain '..'".to_string());
            }
            // The path is written to fstab as is, so allow only characters that need
            // no escaping there.
            if !segment
                .to_string_lossy()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                return Err("mount_point name may only use A-Z, a-z, 0-9, '.', '_', '-'".to_string());
            }
        }
        _ => return Err("mount_point contains an invalid path component".to_string()),
    }

    Ok(())
}

/// Parse `/proc/mounts` contents and check whether `mount_point` is currently a
/// network mount whose source matches `source`.
fn is_mounted(proc_mounts: &str, mount_point: &str, source: &str) -> bool {
    network_mounts(proc_mounts)
        .any(|(mount_source, mount_dir)| mount_dir == mount_point && same_source(&mount_source, source))
}

/// Whether any network share is mounted at `mount_point`.
fn has_network_mount(proc_mounts: &str, mount_point: &str) -> bool {
    network_mounts(proc_mounts).any(|(_, mount_dir)| mount_dir == mount_point)
}

/// Resolve a binary name (e.g. `mount.cifs`) against the fixed, root-owned
/// candidate directory list - never the caller's inherited `$PATH`.
fn resolve_binary(name: &str) -> Result<PathBuf, String> {
    for dir in BIN_CANDIDATE_DIRS {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "could not locate '{name}' in any of {BIN_CANDIDATE_DIRS:?}"
    ))
}

/// What `mount` and `persist` do about the share's credentials file.
#[derive(Debug, PartialEq, Eq)]
enum CredentialsAction {
    Write,
    Reuse,
    Omit,
}

fn has_credentials(request: &Request) -> bool {
    request.username.is_some() || request.password.is_some()
}

/// Supplied credentials replace the share's file. Blank ones (the GUI dialog sends
/// empty strings) are written only if there is no file, so they never wipe a saved
/// password. Used by `mount` and `persist`.
fn persist_credentials_action(request: &Request, existing_file: bool) -> CredentialsAction {
    let blank = [&request.username, &request.password]
        .iter()
        .all(|v| v.as_deref().unwrap_or("").is_empty());
    if has_credentials(request) && !(blank && existing_file) {
        CredentialsAction::Write
    } else if existing_file {
        CredentialsAction::Reuse
    } else {
        CredentialsAction::Omit
    }
}

/// The options of a mount or fstab entry. `FORCED_OPTIONS` follow the caller's,
/// because `mount.cifs`/`mount.nfs` let a later option override an earlier one.
fn mount_options(options: &str, cred_path: Option<&Path>) -> String {
    let mut opts: Vec<String> = Vec::new();
    if !options.is_empty() {
        opts.push(options.to_string());
    }
    if let Some(cred_path) = cred_path {
        opts.push(format!("credentials={}", cred_path.display()));
    }
    opts.extend(FORCED_OPTIONS.iter().map(|o| o.to_string()));
    opts.join(",")
}

/// Build the `/etc/fstab` line for a network share mount, tagged with
/// `# drivedock:<slug>` so it can be found/replaced/removed idempotently.
/// `nofail` (an unreachable share must not stop boot) and `_netdev` (without it,
/// systemd's fstab generator does not order the mount after network availability)
/// are always included.
fn build_fstab_line(
    source: &str,
    mount_point: &str,
    fs_type: &str,
    options: &str,
    cred_path: Option<&str>,
    slug: &str,
) -> String {
    let mut opts = mount_options(options, cred_path.map(Path::new));
    // `nofail`: an unreachable share must not stop boot.
    for required in ["_netdev", "nofail"] {
        if !opts.split(',').any(|o| o == required) {
            opts.push(',');
            opts.push_str(required);
        }
    }

    // fstab splits fields on spaces and decodes `\040` back into one.
    let source = source.replace(' ', "\\040");

    format!("{source} {mount_point} {fs_type} {opts} 0 0  # drivedock:{slug}")
}

/// Whether an active entry of `fstab` mounts with the credentials file at `cred_path`.
/// Judged by the option rather than the `# drivedock:` tag, which the lines NixOS
/// generates from `fileSystems` do not carry.
fn fstab_uses_credentials(fstab: &str, cred_path: &str) -> bool {
    fstab
        .lines()
        .map(str::trim_start)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_ascii_whitespace().nth(3))
        .flat_map(|options| options.split(','))
        .filter_map(|option| option.split_once('='))
        .any(|(key, value)| matches!(key, "credentials" | "cred") && value == cred_path)
}

/// Remove any pre-existing line tagged `# drivedock:<slug>` from `fstab_contents`,
/// leaving all other lines (including comments/blank lines) untouched and in order.
///
/// The tag match is anchored to the end of the (trimmed) line rather than a loose
/// substring check: `# drivedock:<slug>` is always appended as trailing content by
/// `build_fstab_line`, so `line.trim_end().ends_with(&tag)` matches only a line whose
/// tag is exactly `slug` - not a line tagged with a different slug that merely starts
/// with `slug` as a prefix (e.g. `"media"` vs `"media2"`), which an unanchored
/// `line.contains(&tag)` would incorrectly match and strip.
fn strip_tagged_line(fstab_contents: &str, slug: &str) -> String {
    let tag = format!("# drivedock:{slug}");
    fstab_contents
        .lines()
        .filter(|line| !line.trim_end().ends_with(&tag))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mount_point_must_match_slug() {
        assert!(check_mount_point_matches_slug("/mnt/media", "media").is_ok());
        assert!(check_mount_point_matches_slug("/mnt/other", "media").is_err());
        assert!(check_mount_point_matches_slug("/mnt/Media", "media").is_err());
    }

    #[test]
    fn test_failure_output_joins_stderr_and_stdout() {
        let out = |stdout: &[u8], stderr: &[u8]| std::process::Output {
            status: Default::default(),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        };
        assert_eq!(failure_output(&out(b"out\n", b"err\n")), "err\nout");
        assert_eq!(failure_output(&out(b"out\n", b"")), "out");
        assert_eq!(failure_output(&out(b"", b"")), "");
    }

    #[test]
    fn test_validate_mount_point_accepts_direct_child() {
        assert!(validate_mount_point("/mnt/media-fileserver").is_ok());
    }

    #[test]
    fn test_validate_mount_point_rejects_outside_base() {
        assert!(validate_mount_point("/etc/passwd").is_err());
        assert!(validate_mount_point("/home/user/mnt/share").is_err());
    }

    #[test]
    fn test_validate_mount_point_rejects_dotdot() {
        assert!(validate_mount_point("/mnt/../etc").is_err());
    }

    #[test]
    fn test_validate_mount_point_rejects_nested_path() {
        assert!(validate_mount_point("/mnt/a/b").is_err());
    }

    #[test]
    fn test_validate_mount_point_rejects_relative_path() {
        assert!(validate_mount_point("mnt/share").is_err());
    }

    #[test]
    fn test_validate_mount_point_rejects_base_itself() {
        assert!(validate_mount_point("/mnt").is_err());
    }

    #[test]
    fn test_is_mounted_matches_network_fs_types() {
        let proc_mounts = "//fileserver/media /mnt/media-fileserver cifs rw,relatime 0 0\n\
             fileserver:/export/media /mnt/nfs-media nfs4 rw,relatime 0 0\n\
             /dev/sda1 / ext4 rw,relatime 0 0\n";
        assert!(is_mounted(
            proc_mounts,
            "/mnt/media-fileserver",
            "//fileserver/media"
        ));
        assert!(is_mounted(
            proc_mounts,
            "/mnt/nfs-media",
            "fileserver:/export/media"
        ));
        assert!(!is_mounted(proc_mounts, "/", "/dev/sda1"));
    }

    #[test]
    fn test_is_mounted_decodes_escaped_source() {
        let proc_mounts = "//fileserver/My\\040Share /mnt/myshare cifs rw 0 0\n";
        assert!(is_mounted(proc_mounts, "/mnt/myshare", "//fileserver/My Share"));
    }

    #[test]
    fn test_build_fstab_line_escapes_spaces_in_source() {
        let line = build_fstab_line("//fileserver/My Share", "/mnt/myshare", "cifs", "", None, "myshare");
        assert_eq!(
            line,
            "//fileserver/My\\040Share /mnt/myshare cifs nosuid,nodev,_netdev,nofail 0 0  # drivedock:myshare"
        );
    }

    #[test]
    fn test_is_mounted_ignores_host_and_smb_share_case() {
        let proc_mounts = "//FileServer/Media /mnt/media cifs rw 0 0\n";
        assert!(is_mounted(proc_mounts, "/mnt/media", "//fileserver/media"));
        let nfs = "FileServer:/Export /mnt/e nfs rw 0 0\n";
        assert!(is_mounted(nfs, "/mnt/e", "fileserver:/Export"));
        assert!(!is_mounted(nfs, "/mnt/e", "fileserver:/export"));
    }

    #[test]
    fn test_is_mounted_rejects_mismatched_source() {
        let proc_mounts = "//fileserver/media /mnt/media-fileserver cifs rw,relatime 0 0\n";
        assert!(!is_mounted(
            proc_mounts,
            "/mnt/media-fileserver",
            "//other/media"
        ));
    }

    #[test]
    fn test_is_mounted_not_present() {
        let proc_mounts = "/dev/sda1 / ext4 rw,relatime 0 0\n";
        assert!(!is_mounted(proc_mounts, "/mnt/media-fileserver", "//fileserver/media"));
    }

    #[test]
    fn test_build_fstab_line_includes_netdev_and_tag() {
        let line = build_fstab_line(
            "//fileserver/media",
            "/mnt/media-fileserver",
            "cifs",
            "uid=1000,gid=1000",
            Some("/etc/drivedock/credentials/media-fileserver.cred"),
            "media-fileserver",
        );
        assert!(line.starts_with("//fileserver/media /mnt/media-fileserver cifs "));
        assert!(line.contains("_netdev"));
        assert!(line.contains("nofail"));
        assert!(line.contains("credentials=/etc/drivedock/credentials/media-fileserver.cred"));
        assert!(line.ends_with("# drivedock:media-fileserver"));
    }

    #[test]
    fn test_build_fstab_line_always_adds_nosuid_nodev() {
        let line = build_fstab_line("host:/export", "/mnt/nfs-share", "nfs", "ro", None, "nfs-share");
        assert_eq!(
            line,
            "host:/export /mnt/nfs-share nfs ro,nosuid,nodev,_netdev,nofail 0 0  # drivedock:nfs-share"
        );
    }

    #[test]
    fn test_build_fstab_line_does_not_duplicate_netdev() {
        let line = build_fstab_line(
            "host:/export",
            "/mnt/nfs-share",
            "nfs",
            "_netdev,ro",
            None,
            "nfs-share",
        );
        assert_eq!(line.matches("_netdev").count(), 1);
    }

    #[test]
    fn test_strip_tagged_line_removes_only_matching_slug() {
        let fstab = "UUID=1234 / ext4 defaults 0 1\n\
             //fileserver/media /mnt/media-fileserver cifs defaults,_netdev 0 0  # drivedock:media-fileserver\n\
             host:/export /mnt/other-share nfs defaults,_netdev 0 0  # drivedock:other-share\n";
        let stripped = strip_tagged_line(fstab, "media-fileserver");
        assert!(!stripped.contains("drivedock:media-fileserver"));
        assert!(stripped.contains("drivedock:other-share"));
        assert!(stripped.contains("UUID=1234"));
    }

    #[test]
    fn test_strip_tagged_line_does_not_match_prefix_slug() {
        // Regression test for the unanchored-substring bug: "media" must not strip a
        // line tagged "# drivedock:media2", even though "# drivedock:media" is a
        // string-prefix of "# drivedock:media2".
        let fstab = "UUID=1234 / ext4 defaults 0 1\n\
             //fileserver/media /mnt/media cifs defaults,_netdev 0 0  # drivedock:media\n\
             //fileserver/media2 /mnt/media2 cifs defaults,_netdev 0 0  # drivedock:media2\n";
        let stripped = strip_tagged_line(fstab, "media");
        assert!(!stripped.contains("drivedock:media\n"));
        assert!(!stripped.lines().any(|l| l.trim_end().ends_with("# drivedock:media")));
        assert!(stripped.contains("drivedock:media2"));
        assert!(stripped.contains("UUID=1234"));
    }

    #[test]
    fn test_persist_then_strip_round_trip() {
        let existing = "UUID=1234 / ext4 defaults 0 1\n";
        let line = build_fstab_line(
            "//fileserver/media",
            "/mnt/media-fileserver",
            "cifs",
            "",
            None,
            "media-fileserver",
        );
        let mut with_entry = existing.to_string();
        with_entry.push_str(&line);
        with_entry.push('\n');
        assert!(with_entry.contains("drivedock:media-fileserver"));

        let stripped = strip_tagged_line(&with_entry, "media-fileserver");
        assert!(!stripped.contains("drivedock:media-fileserver"));
        assert!(stripped.contains("UUID=1234"));
    }

    /// A request shaped like the ones the GUI sends.
    fn cifs_request() -> Request {
        Request {
            share_name: "media".to_string(),
            fs_type: "cifs".to_string(),
            source: "//fileserver/media".to_string(),
            mount_point: "/mnt/media".to_string(),
            options: String::new(),
            username: None,
            password: None,
            domain: None,
        }
    }

    #[test]
    fn test_check_slug_free_refuses_another_sources_name() {
        let request = cifs_request();
        let check = |mounts, fstab| check_slug_free(&request, "media", mounts, fstab);
        assert!(check("//other/media /mnt/media cifs rw 0 0\n", "").is_err());
        let tagged = "//other/media /mnt/x cifs _netdev 0 0  # drivedock:media\n";
        assert!(check("", tagged).is_err());
        // Mounted elsewhere than the request says, under the slug's own directory.
        let mut elsewhere = cifs_request();
        elsewhere.mount_point = "/mnt/other".to_string();
        let mounted = "//other/media /mnt/media cifs rw 0 0\n";
        assert!(check_slug_free(&elsewhere, "media", mounted, "").is_err());
        assert_eq!(check("//fileserver/media /mnt/media cifs rw 0 0\n", ""), Ok(()));
        let prefix = "//other/media /mnt/media2 cifs _netdev 0 0  # drivedock:media2\n";
        assert_eq!(check("", prefix), Ok(()), "prefix of another slug");
        assert_eq!(check("", "//other/tv /mnt/tv cifs _netdev 0 0  # drivedock:tv\n"), Ok(()));
    }

    #[test]
    fn test_validate_request_allows_only_network_fs_types() {
        for fs_type in ["cifs", "nfs", "nfs4"] {
            let mut request = cifs_request();
            request.fs_type = fs_type.to_string();
            if fs_type != "cifs" {
                request.source = "fileserver:/export".to_string();
            }
            assert_eq!(validate_request(&request), Ok(()), "{fs_type}");
        }
        for fs_type in ["", "ext4", "cifs ", "cifs\t", "cifs\0", "cifs\n/dev/sda1 / ext4 defaults 0 0"] {
            let mut request = cifs_request();
            request.fs_type = fs_type.to_string();
            assert!(validate_request(&request).is_err(), "{fs_type:?}");
        }
    }

    #[test]
    fn test_validate_request_checks_source_shape_and_characters() {
        let accepted = [
            ("cifs", "//fileserver/media"),
            ("cifs", "//fileserver/My%20Share"),
            ("nfs", "fileserver:/export/media"),
            ("nfs4", "[fe80::1]:/export"),
            ("cifs", "//fileserver/My Share"),
            ("cifs", "//fileserver/Café"),
            ("nfs", "fileserver:/my export"),
            ("cifs", "//fileserver/My\u{3000}Share"),
            ("cifs", "//fileserver/me\u{a0}dia"),
        ];
        for (fs_type, source) in accepted {
            let mut request = cifs_request();
            request.fs_type = fs_type.to_string();
            request.source = source.to_string();
            assert_eq!(validate_request(&request), Ok(()), "{source:?}");
        }

        let rejected = [
            ("cifs", ""),
            ("cifs", "///media"),
            ("cifs", "/dev/sda1"),
            ("cifs", "-oremount"),
            ("cifs", "//file server/media"),
            ("cifs", "//file\u{3000}server/media"),
            ("nfs", "file server:/export"),
            ("cifs", "//fileserver/me\tdia"),
            ("cifs", "//fileserver/me\0dia"),
            ("cifs", "//fileserver/me\\040dia"),
            ("cifs", "//fileserver/media\n/dev/sda1 / ext4 defaults 0 0"),
            ("nfs", "//fileserver/media"),
            ("nfs", ":/export"),
            ("nfs", "fileserver"),
            ("nfs", "-v:/export"),
            ("nfs", "#fileserver:/export"),
            ("cifs", "//fileserver/media,sec=none"),
            ("cifs", "//fileserver,guest/media"),
        ];
        for (fs_type, source) in rejected {
            let mut request = cifs_request();
            request.fs_type = fs_type.to_string();
            request.source = source.to_string();
            assert!(validate_request(&request).is_err(), "{source:?}");
        }
    }

    #[test]
    fn test_validate_request_allow_lists_options() {
        let accepted = [
            "",
            "ro",
            "rw,_netdev,nofail,noauto",
            "soft",
            "hard",
            "uid=1000,gid=1000",
            "vers=3.0",
            "file_mode=0644,dir_mode=0755",
        ];
        for options in accepted {
            let mut request = cifs_request();
            request.options = options.to_string();
            assert_eq!(validate_request(&request), Ok(()), "{options:?}");
        }

        let rejected = [
            "credentials=/etc/shadow",
            "user",
            "exec",
            "suid",
            "dev",
            "uid=",
            "uid=root",
            "vers=3.0 0 0",
            "file_mode=0999",
            "ro,",
            "ro, rw",
            "ro\t",
            "uid=1000\0",
            "ro\n/dev/sda1 / ext4 defaults 0 0",
        ];
        for options in rejected {
            let mut request = cifs_request();
            request.options = options.to_string();
            assert!(validate_request(&request).is_err(), "{options:?}");
        }
    }

    #[test]
    fn test_validate_request_rejects_unsafe_mount_point_characters() {
        let mut request = cifs_request();
        request.mount_point = "/mnt/My_share-1.2".to_string();
        assert_eq!(validate_request(&request), Ok(()));

        for mount_point in [
            "/mnt/me dia",
            "/mnt/me\tdia",
            "/mnt/me\0dia",
            "/mnt/me\\040dia",
            "/mnt/media#",
            "/mnt/media\n",
            "/mnt/media\n/dev/sda1",
        ] {
            request.mount_point = mount_point.to_string();
            assert!(validate_request(&request).is_err(), "{mount_point:?}");
        }
    }

    #[test]
    fn test_validate_request_rejects_line_breaks_in_credentials() {
        let mut request = cifs_request();
        request.username = Some("jane doe".to_string());
        request.password = Some("p@ss word\t\\#,=".to_string());
        request.domain = Some(String::new());
        assert_eq!(validate_request(&request), Ok(()));

        for bad in ["a\nb", "a\rb", "a\0b"] {
            for field in 0..3 {
                let mut request = cifs_request();
                let value = Some(bad.to_string());
                match field {
                    0 => request.username = value,
                    1 => request.password = value,
                    _ => request.domain = value,
                }
                assert!(validate_request(&request).is_err(), "field {field}: {bad:?}");
            }
        }
    }

    #[test]
    fn test_persist_writes_supplied_credentials() {
        let mut request = cifs_request();
        request.username = Some("jane".to_string());
        request.password = Some("secret".to_string());
        for existing_file in [false, true] {
            assert_eq!(
                persist_credentials_action(&request, existing_file),
                CredentialsAction::Write
            );
        }
    }

    #[test]
    fn test_persist_without_credentials_reuses_existing_file_only() {
        let request = cifs_request();
        assert_eq!(persist_credentials_action(&request, true), CredentialsAction::Reuse);
        assert_eq!(persist_credentials_action(&request, false), CredentialsAction::Omit);
    }

    #[test]
    fn test_persist_blank_credentials_never_replace_existing_file() {
        let mut request = cifs_request();
        request.username = Some(String::new());
        request.password = Some(String::new());
        assert_eq!(persist_credentials_action(&request, true), CredentialsAction::Reuse);
        assert_eq!(persist_credentials_action(&request, false), CredentialsAction::Write);

        request.password = Some("secret".to_string());
        assert_eq!(persist_credentials_action(&request, true), CredentialsAction::Write);
    }

    #[test]
    fn test_mount_options_always_end_in_nosuid_nodev() {
        let cred = Path::new("/etc/drivedock/credentials/media.cred");
        assert_eq!(mount_options("", None), "nosuid,nodev");
        assert_eq!(mount_options("ro,vers=3.0", None), "ro,vers=3.0,nosuid,nodev");
        assert_eq!(
            mount_options("", Some(cred)),
            "credentials=/etc/drivedock/credentials/media.cred,nosuid,nodev"
        );
        assert_eq!(
            mount_options("ro", Some(cred)),
            "ro,credentials=/etc/drivedock/credentials/media.cred,nosuid,nodev"
        );
    }

    #[test]
    fn test_resolve_binary_missing_returns_err() {
        // A name that will not exist in any candidate directory in the test sandbox.
        assert!(resolve_binary("definitely-not-a-real-binary-xyz").is_err());
    }

    #[test]
    fn test_fstab_uses_credentials_only_for_active_entries_naming_the_file() {
        let cred = "/etc/drivedock/credentials/media.cred";
        // As written by `persist`, and as NixOS generates it from `fileSystems` (no tag).
        for fstab in [
            "//fs/media /mnt/media cifs credentials=/etc/drivedock/credentials/media.cred,nosuid,nodev,_netdev,nofail 0 0  # drivedock:media\n",
            "UUID=1 / ext4 defaults 0 1\n//fs/media\t/mnt/media\tcifs\t_netdev,credentials=/etc/drivedock/credentials/media.cred\t0\t0\n",
            "//fs/media /mnt/media cifs cred=/etc/drivedock/credentials/media.cred 0 0\n",
        ] {
            assert!(fstab_uses_credentials(fstab, cred), "{fstab:?}");
        }
        for fstab in [
            "",
            "# //fs/media /mnt/media cifs credentials=/etc/drivedock/credentials/media.cred 0 0\n",
            "  #//fs/media /mnt/media cifs credentials=/etc/drivedock/credentials/media.cred 0 0\n",
            "//fs/media2 /mnt/media2 cifs credentials=/etc/drivedock/credentials/media2.cred 0 0  # drivedock:media2\n",
            "//fs/media /mnt/media cifs nosuid,nodev 0 0  # credentials=/etc/drivedock/credentials/media.cred\n",
        ] {
            assert!(!fstab_uses_credentials(fstab, cred), "{fstab:?}");
        }
    }

    #[test]
    fn test_unused_credentials_are_removed_and_used_ones_kept() {
        let (fstab, _) = fstab_fixture("credentials");
        let cred = fstab.with_file_name("media.cred");
        let entry = format!("//fs/media /mnt/media cifs credentials={} 0 0\n", cred.display());

        fs::write(&cred, "password=secret\n").unwrap();
        fs::write(&fstab, entry).unwrap();
        remove_unused_credentials(&fstab, &cred).unwrap();
        assert!(cred.exists(), "an fstab entry still uses it");

        fs::write(&fstab, "UUID=1 / ext4 defaults 0 1\n").unwrap();
        remove_unused_credentials(&fstab, &cred).unwrap();
        assert!(!cred.exists(), "no entry uses it");

        // Nothing left to remove is not an error.
        remove_unused_credentials(&fstab, &cred).unwrap();

        fs::write(&cred, "password=secret\n").unwrap();
        fs::remove_file(&fstab).unwrap();
        remove_unused_credentials(&fstab, &cred).unwrap();
        assert!(!cred.exists(), "no fstab at all");

        // An unreadable fstab may still use it.
        fs::write(&cred, "password=secret\n").unwrap();
        fs::create_dir(&fstab).unwrap();
        assert!(remove_unused_credentials(&fstab, &cred).is_err());
        assert!(cred.exists());
        fs::remove_dir_all(fstab.parent().unwrap()).unwrap();
    }

    #[test]
    fn test_finish_mount_deletes_unused_credentials_only_as_documented() {
        let (fstab, _) = fstab_fixture("finish");
        let cred = fstab.with_file_name("media.cred");
        let entry = format!("//fs/media /mnt/media cifs credentials={} 0 0\n", cred.display());
        let finish = |mounted: Result<(), String>, written| {
            finish_mount(mounted, Some(&cred), written, &fstab)
        };
        let fail = || Err("mount failed".to_string());

        fs::write(&fstab, "UUID=1 / ext4 defaults 0 1\n").unwrap();
        // Success: the file goes, written by this request or saved earlier.
        for written in [true, false] {
            fs::write(&cred, "password=secret\n").unwrap();
            assert_eq!(finish(Ok(()), written), Ok(()));
            assert!(!cred.exists(), "mounted, written={written}");
        }
        // Failure: only a file this request wrote goes.
        fs::write(&cred, "password=secret\n").unwrap();
        assert_eq!(finish(fail(), false), Err("mount failed".to_string()));
        assert!(cred.exists());
        assert_eq!(finish(fail(), true), Err("mount failed".to_string()));
        assert!(!cred.exists());

        // An fstab entry that uses it keeps it.
        fs::write(&fstab, entry).unwrap();
        fs::write(&cred, "password=secret\n").unwrap();
        assert_eq!(finish(Ok(()), true), Ok(()));
        assert!(cred.exists());

        // No credentials file at all (NFS) is fine.
        assert_eq!(finish_mount(Ok(()), None, false, &fstab), Ok(()));

        // A cleanup failure after a successful mount is reported as such.
        fs::remove_file(&fstab).unwrap();
        fs::create_dir(&fstab).unwrap();
        let error = finish(Ok(()), true).unwrap_err();
        assert!(error.starts_with("mounted, but "), "{error}");
        fs::remove_dir_all(fstab.parent().unwrap()).unwrap();
    }

    #[test]
    fn test_unmount_finds_the_credentials_named_after_the_mount_point() {
        assert_eq!(
            mount_point_credentials("/mnt/media-fs_1"),
            Some(PathBuf::from("/etc/drivedock/credentials/media-fs_1.cred"))
        );
        // `mount` never uses such a directory, so no file belongs to it.
        for mount_point in ["/mnt/Media", "/mnt/my.share"] {
            assert_eq!(mount_point_credentials(mount_point), None, "{mount_point}");
        }
    }

    #[test]
    fn test_has_network_mount_of_any_source() {
        let proc_mounts = "//other/media /mnt/media cifs rw 0 0\n";
        assert!(has_network_mount(proc_mounts, "/mnt/media"));
        assert!(!has_network_mount(proc_mounts, "/mnt/media2"));
    }

    /// A fresh directory holding an `fstab` path and a lock path.
    fn fstab_fixture(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("drivedock-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        (dir.join("fstab"), dir.join("fstab.lock"))
    }

    #[test]
    fn test_concurrent_rewrites_keep_every_line() {
        let (fstab, lock) = fstab_fixture("concurrent");
        fs::write(&fstab, "# existing\n").unwrap();

        let writers: Vec<_> = (0..16)
            .map(|writer| {
                let (fstab, lock) = (fstab.clone(), lock.clone());
                std::thread::spawn(move || {
                    for n in 0..25 {
                        rewrite_locked(&fstab, &lock, |old| format!("{old}line-{writer}-{n}\n"))
                            .unwrap();
                    }
                })
            })
            .collect();
        let failed = writers.into_iter().filter_map(|w| w.join().err()).count();

        assert_eq!(failed, 0, "writers failed");
        assert_eq!(fs::read_to_string(&fstab).unwrap().lines().count(), 1 + 16 * 25);
        fs::remove_dir_all(fstab.parent().unwrap()).unwrap();
    }

    #[test]
    fn test_rewrite_creates_a_missing_file() {
        let (fstab, lock) = fstab_fixture("missing");

        rewrite_locked(&fstab, &lock, |old| format!("{old}line\n")).unwrap();

        assert_eq!(fs::read_to_string(&fstab).unwrap(), "line\n");
        assert_eq!(fs::metadata(&fstab).unwrap().permissions().mode() & 0o7777, 0o644);
        fs::remove_dir_all(fstab.parent().unwrap()).unwrap();
    }

    #[test]
    fn test_rewrite_keeps_the_existing_mode() {
        let (fstab, lock) = fstab_fixture("mode");
        fs::write(&fstab, "old\n").unwrap();
        fs::set_permissions(&fstab, fs::Permissions::from_mode(0o640)).unwrap();

        rewrite_locked(&fstab, &lock, |old| format!("{old}new\n")).unwrap();

        assert_eq!(fs::metadata(&fstab).unwrap().permissions().mode() & 0o7777, 0o640);
        fs::remove_dir_all(fstab.parent().unwrap()).unwrap();
    }

    #[test]
    fn test_rewrite_refuses_a_symlink() {
        let (fstab, lock) = fstab_fixture("symlink");
        let target = fstab.with_file_name("static-fstab");
        fs::write(&target, "generated\n").unwrap();
        std::os::unix::fs::symlink(&target, &fstab).unwrap();

        let result = rewrite_locked(&fstab, &lock, |old| format!("{old}new\n"));

        assert!(result.is_err());
        assert!(is_symlink(&fstab));
        assert_eq!(fs::read_to_string(&target).unwrap(), "generated\n");
        fs::remove_dir_all(fstab.parent().unwrap()).unwrap();
    }
}

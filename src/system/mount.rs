//! Dock, undock and "permanently dock" for local drives, through UDisks2.
//!
//! The local counterpart of `crate::network::mount`. UDisks2 itself performs the
//! Polkit authorization prompt - no manual `pkexec` subprocess is spawned here.

use anyhow::{anyhow, bail};
use std::path::Path;

use crate::dock::{self, DockResult};
use crate::share_name::slugify;
use crate::system::local::{is_critical_mount, MountedDrive};
use crate::udisks::Udisks;

/// The UDisks2 object of `drive`, and the connection it was found on.
async fn block_object(drive: &MountedDrive) -> anyhow::Result<(Udisks, udisks2::Object)> {
    let udisks = Udisks::new().await?;
    let object = udisks
        .find_block_object(&drive.device, drive.uuid.as_deref())
        .await?;
    Ok((udisks, object))
}

/// Mount `drive`. Returns where it was mounted.
pub async fn mount_drive(drive: &MountedDrive) -> anyhow::Result<String> {
    let (udisks, object) = block_object(drive).await?;
    udisks.mount(&object).await
}

/// What happened to the physical drive after a successful unmount.
#[derive(Debug)]
pub enum PowerOff {
    /// Powered off: safe to unplug.
    Done,
    /// Left on: not a removable drive (or a card reader, or some USB sticks), or
    /// another partition of it is still mounted.
    Skipped,
    /// Powering off failed; the unmount itself succeeded.
    Failed(anyhow::Error),
}

/// Unmount `drive` from `mount_point`, unless that is a critical system mount.
/// Removable media is then powered off, so it is safe to unplug.
pub async fn unmount_drive(drive: &MountedDrive, mount_point: &Path) -> anyhow::Result<PowerOff> {
    tracing::info!("Attempting to unmount: {}", mount_point.display());

    if !mount_point.exists() {
        bail!("Mount point not found: {}", mount_point.display());
    }

    if is_critical_mount(mount_point) {
        tracing::warn!(
            "Attempted to unmount critical system mount: {}",
            mount_point.display()
        );
        bail!("Device is a critical system mount and cannot be unmounted");
    }

    let (udisks, object) = block_object(drive)
        .await
        .map_err(|e| anyhow!("Unmount failed: {e}"))?;

    udisks
        .unmount(&object)
        .await
        .map_err(|e| unmount_error(e, mount_point))?;

    tracing::info!("Successfully unmounted: {}", mount_point.display());
    Ok(match udisks.power_off_if_removable(&object).await {
        Ok(true) => PowerOff::Done,
        Ok(false) => PowerOff::Skipped,
        Err(e) => {
            tracing::warn!("Power off after unmount failed: {e}");
            PowerOff::Failed(e)
        }
    })
}

/// The user-facing error for a failed unmount, chosen by the UDisks2 D-Bus error
/// name (`udisks2::Error`), not by its message text.
fn unmount_error(err: anyhow::Error, mount_point: &Path) -> anyhow::Error {
    match err.downcast_ref::<udisks2::Error>() {
        Some(udisks2::Error::DeviceBusy) => {
            anyhow!("Device is busy: {}", mount_point.display())
        }
        Some(
            udisks2::Error::NotAuthorized
            | udisks2::Error::NotAuthorizedCanObtain
            | udisks2::Error::NotAuthorizedDismissed,
        ) => anyhow!("Permission denied: unmounting requires elevated privileges"),
        _ => anyhow!("Unmount failed: {err}"),
    }
}

/// fstab options of a permanent local dock. `nofail` keeps an unplugged drive from
/// stopping boot (without it `local-fs.target` requires the mount).
const PERMANENT_OPTIONS: &str = "defaults,nofail";

/// The stable mount point for a permanently docked `drive`: `/mnt/<label>`, or
/// `/mnt/<uuid>` when the label is empty or has no ASCII letters or digits. If
/// `mounts` (`/etc/fstab` and `/proc/mounts` text) already uses that directory, or
/// it holds files (a mount would hide them), unless it is `own_dir`, where the drive
/// is mounted now, the UUID is appended, so two drives with one label do not
/// share a mount point. The session path (`/run/media/<user>/..`) only exists while
/// a user is logged in. `None` if there is neither a label nor a UUID.
fn permanent_mount_point(
    label: &str,
    uuid: &str,
    mounts: &str,
    own_dir: Option<&Path>,
    has_files: &dyn Fn(&Path) -> bool,
) -> Option<String> {
    let uuid = slugify(uuid);
    let label: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect::<String>()
        .to_ascii_lowercase();
    let base = if label.chars().any(|c| c.is_ascii_alphanumeric()) {
        label
    } else {
        uuid.clone()
    };
    if base.is_empty() {
        return None;
    }
    let taken = |slug: &str| {
        let dir = format!("/mnt/{slug}");
        // The drive's own current mount (e.g. from its removed entry) is not a clash.
        if own_dir == Some(Path::new(&dir)) {
            return false;
        }
        has_files(Path::new(&dir))
            || mounts
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split_ascii_whitespace().nth(1))
            .any(|d| Path::new(d) == Path::new(&dir))
    };
    let slug = if taken(&base) && !uuid.is_empty() && base != uuid {
        format!("{base}-{uuid}")
    } else {
        base
    };
    Some(format!("/mnt/{slug}"))
}

/// Turn "permanently dock" on or off for `drive`, mounted at `mount_point`.
///
/// On both OSes this performs the UDisks2 `AddConfigurationItem`/
/// `RemoveConfigurationItem` fstab write, which survives a plain reboot. On NixOS,
/// enabling additionally returns guidance for making the mount durable across a
/// future `nixos-rebuild` (a materially different, weaker guarantee than on
/// non-NixOS - this asymmetry is surfaced in the returned message).
pub async fn set_permanent(
    drive: &MountedDrive,
    mount_point: &Path,
    enable: bool,
) -> anyhow::Result<DockResult> {
    let (udisks, object) = block_object(drive).await?;
    let mount_point = if enable {
        let mut mounts = std::fs::read_to_string("/etc/fstab").unwrap_or_default();
        mounts.push('\n');
        mounts.push_str(&crate::mount_table::read_proc_mounts().unwrap_or_default());
        let label = udisks.label_for(&object).await.unwrap_or_default();
        let uuid = udisks.uuid_for(&object).await.or_else(|| drive.uuid.clone());
        permanent_mount_point(
            &label,
            uuid.as_deref().unwrap_or_default(),
            &mounts,
            Some(mount_point),
            &|dir| std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()),
        )
            .ok_or_else(|| anyhow!("{} has no name or UUID to mount it by", drive.device))?
    } else {
        // The entry written when enabling, not the session path it is mounted at.
        drive
            .fstab_dirs
            .first()
            .map_or_else(|| mount_point.display().to_string(), |d| d.display().to_string())
    };

    if enable {
        dock::fstab::add_entry(&udisks, &object, &mount_point, &drive.fs_type, PERMANENT_OPTIONS).await?;
    } else {
        dock::fstab::remove_entry(&udisks, &object).await?;
    }

    let uuid = udisks.uuid_for(&object).await;
    let message = dock::status_message(dock::detect_os(), enable, &mount_point, || {
        dock::nixos::config_snippet_message(&mount_point, &drive.fs_type, PERMANENT_OPTIONS, uuid.as_deref())
    });

    Ok(DockResult { message })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_permanent_options_include_nofail() {
        assert!(PERMANENT_OPTIONS.split(',').any(|o| o == "nofail"));
    }

    #[test]
    fn test_permanent_mount_point_is_stable_not_session_path() {
        assert_eq!(
            permanent_mount_point("My Disk", "AB-12", "", None, &|_| false).as_deref(),
            Some("/mnt/mydisk")
        );
    }

    #[test]
    fn test_permanent_mount_point_falls_back_to_uuid() {
        for name in ["", "Фото", "--", "_"] {
            assert_eq!(
                permanent_mount_point(name, "AB-12", "", None, &|_| false).as_deref(),
                Some("/mnt/ab-12")
            );
        }
        assert_eq!(permanent_mount_point("", "", "", None, &|_| false), None);
    }

    #[test]
    fn test_permanent_mount_point_avoids_a_taken_directory() {
        let fstab = "UUID=1 /mnt/mydisk ext4 defaults,nofail 0 2\n";
        assert_eq!(
            permanent_mount_point("My Disk", "AB-12", fstab, None, &|_| false).as_deref(),
            Some("/mnt/mydisk-ab-12")
        );
    }

    #[test]
    fn test_permanent_mount_point_keeps_the_drives_own_directory() {
        let mounts = "/dev/sdb1 /mnt/mydisk ext4 rw 0 0\n";
        let own = Some(Path::new("/mnt/mydisk"));
        assert_eq!(
            permanent_mount_point("My Disk", "AB-12", mounts, own, &|_| true).as_deref(),
            Some("/mnt/mydisk")
        );
    }

    #[test]
    fn test_permanent_mount_point_avoids_a_directory_with_files() {
        let has_files = |dir: &Path| dir == Path::new("/mnt/mydisk");
        assert_eq!(
            permanent_mount_point("My Disk", "AB-12", "", None, &has_files).as_deref(),
            Some("/mnt/mydisk-ab-12")
        );
    }

    #[test]
    fn test_is_critical_mount() {
        assert!(is_critical_mount(Path::new("/")));
        assert!(is_critical_mount(Path::new("/boot")));
        assert!(is_critical_mount(Path::new("/usr")));
        assert!(!is_critical_mount(Path::new("/mnt/data")));
        assert!(!is_critical_mount(Path::new("/run/media/user/disk")));
    }

    #[test]
    fn unmount_error_follows_the_dbus_error_not_the_text() {
        let mp = Path::new("/mnt/data");
        let busy = unmount_error(anyhow::Error::new(udisks2::Error::DeviceBusy), mp);
        assert_eq!(busy.to_string(), "Device is busy: /mnt/data");

        let denied = unmount_error(anyhow::Error::new(udisks2::Error::NotAuthorized), mp);
        assert!(denied.to_string().starts_with("Permission denied"), "{denied}");

        // Message text that merely mentions "busy" is not a busy error.
        let other = unmount_error(anyhow!("the busy bee permission"), mp);
        assert!(other.to_string().starts_with("Unmount failed"), "{other}");
    }

    #[test]
    fn test_unmount_drive_refuses_a_critical_mount() {
        // No such device, so this can never unmount anything.
        let drive = MountedDrive {
            device: "/dev/drivedock-no-such-device".to_string(),
            name: "root".to_string(),
            uuid: None,
            mount_point: Some("/".into()),
            fs_type: "ext4".to_string(),
            total_size: None,
            used_space: None,
            is_safe_to_unmount: false,
            fstab_dirs: Vec::new(),
        };
        let result = glib::MainContext::new().block_on(unmount_drive(&drive, Path::new("/")));

        let err = result.expect_err("a critical mount must be refused");
        assert!(err.to_string().contains("critical system mount"), "{err}");
    }
}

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

/// Unmount `drive` from `mount_point`, unless that is a critical system mount.
pub async fn unmount_drive(drive: &MountedDrive, mount_point: &Path) -> anyhow::Result<()> {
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

    udisks.unmount(&object).await.map_err(|e| {
        let msg = e.to_string();
        if msg.contains("busy") || msg.contains("in use") || msg.contains("Busy") {
            anyhow!("Device is busy: {}", mount_point.display())
        } else if msg.contains("NotAuthorized") || msg.contains("permission") {
            anyhow!("Permission denied: unmounting requires elevated privileges")
        } else {
            anyhow!("Unmount failed: {msg}")
        }
    })?;

    tracing::info!("Successfully unmounted: {}", mount_point.display());
    Ok(())
}

/// fstab options of a permanent local dock. `nofail` keeps an unplugged drive from
/// stopping boot (without it `local-fs.target` requires the mount).
const PERMANENT_OPTIONS: &str = "defaults,nofail";

/// The stable mount point for a permanently docked `drive`: `/mnt/<label>`, or
/// `/mnt/<uuid>` when the label has no ASCII letters or digits. If `fstab` already
/// uses that directory, the UUID is appended, so two drives with one label do not
/// share a mount point. The session path (`/run/media/<user>/..`) only exists while
/// a user is logged in. `None` if the drive has neither a label nor a UUID.
fn permanent_mount_point(drive: &MountedDrive, fstab: &str) -> Option<String> {
    let uuid = slugify(drive.uuid.as_deref().unwrap_or_default());
    let label: String = drive
        .name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect::<String>()
        .to_ascii_lowercase();
    let base = if label.is_empty() { uuid.clone() } else { label };
    if base.is_empty() {
        return None;
    }
    let taken = |slug: &str| {
        let dir = format!("/mnt/{slug}");
        fstab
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
        let fstab = std::fs::read_to_string("/etc/fstab").unwrap_or_default();
        permanent_mount_point(drive, &fstab)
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

    fn drive(name: &str, uuid: Option<&str>) -> MountedDrive {
        MountedDrive {
            device: "/dev/sdb1".to_string(),
            name: name.to_string(),
            uuid: uuid.map(str::to_string),
            mount_point: Some("/run/media/user/x".into()),
            fs_type: "ext4".to_string(),
            total_size: None,
            used_space: None,
            is_safe_to_unmount: true,
            fstab_dirs: Vec::new(),
        }
    }

    #[test]
    fn test_permanent_options_include_nofail() {
        assert!(PERMANENT_OPTIONS.split(',').any(|o| o == "nofail"));
    }

    #[test]
    fn test_permanent_mount_point_is_stable_not_session_path() {
        assert_eq!(
            permanent_mount_point(&drive("My Disk", Some("AB-12")), "").as_deref(),
            Some("/mnt/mydisk")
        );
    }

    #[test]
    fn test_permanent_mount_point_falls_back_to_uuid() {
        for name in ["", "Фото"] {
            assert_eq!(
                permanent_mount_point(&drive(name, Some("AB-12")), "").as_deref(),
                Some("/mnt/ab-12")
            );
        }
        assert_eq!(permanent_mount_point(&drive("", None), ""), None);
    }

    #[test]
    fn test_permanent_mount_point_avoids_a_taken_directory() {
        let fstab = "UUID=1 /mnt/mydisk ext4 defaults,nofail 0 2\n";
        assert_eq!(
            permanent_mount_point(&drive("My Disk", Some("AB-12")), fstab).as_deref(),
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

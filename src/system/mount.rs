//! Dock, undock and "permanently dock" for local drives, through UDisks2.
//!
//! The local counterpart of `crate::network::mount`. UDisks2 itself performs the
//! Polkit authorization prompt - no manual `pkexec` subprocess is spawned here.

use std::path::Path;
use thiserror::Error;

use crate::dock::{self, DockResult};
use crate::system::local::{is_critical_mount, MountedDrive};
use crate::udisks::Udisks;

/// Errors that can occur during unmount operations
#[derive(Error, Debug)]
pub enum UnmountError {
    #[error("Device is busy: {0}")]
    DeviceBusy(String),

    #[error("Permission denied: unmounting requires elevated privileges")]
    PermissionDenied,

    #[error("Mount point not found: {0}")]
    MountPointNotFound(String),

    #[error("Device is a critical system mount and cannot be unmounted")]
    CriticalSystemMount,

    #[error("Unmount failed: {0}")]
    UnmountFailed(String),
}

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
pub async fn unmount_drive(drive: &MountedDrive, mount_point: &Path) -> Result<(), UnmountError> {
    tracing::info!("Attempting to unmount: {}", mount_point.display());

    if !mount_point.exists() {
        return Err(UnmountError::MountPointNotFound(
            mount_point.display().to_string(),
        ));
    }

    if is_critical_mount(mount_point) {
        tracing::warn!(
            "Attempted to unmount critical system mount: {}",
            mount_point.display()
        );
        return Err(UnmountError::CriticalSystemMount);
    }

    let (udisks, object) = block_object(drive)
        .await
        .map_err(|e| UnmountError::UnmountFailed(e.to_string()))?;

    udisks.unmount(&object).await.map_err(|e| {
        let msg = e.to_string();
        if msg.contains("busy") || msg.contains("in use") || msg.contains("Busy") {
            UnmountError::DeviceBusy(mount_point.display().to_string())
        } else if msg.contains("NotAuthorized") || msg.contains("permission") {
            UnmountError::PermissionDenied
        } else {
            UnmountError::UnmountFailed(msg)
        }
    })?;

    tracing::info!("Successfully unmounted: {}", mount_point.display());
    Ok(())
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
    const OPTIONS: &str = "defaults";
    let (udisks, object) = block_object(drive).await?;
    let mount_point = mount_point.display().to_string();

    if enable {
        dock::fstab::add_entry(&udisks, &object, &mount_point, &drive.fs_type, OPTIONS).await?;
    } else {
        dock::fstab::remove_entry(&udisks, &object).await?;
    }

    let uuid = udisks.uuid_for(&object).await;
    let message = dock::status_message(dock::detect_os(), enable, &mount_point, || {
        dock::nixos::config_snippet_message(&mount_point, &drive.fs_type, OPTIONS, uuid.as_deref())
    });

    Ok(DockResult { message })
}

#[cfg(test)]
mod tests {
    use super::*;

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

        assert!(matches!(result, Err(UnmountError::CriticalSystemMount)), "{result:?}");
    }
}

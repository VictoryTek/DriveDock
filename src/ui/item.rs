//! What a row of the Drives list stands for: a local drive or a network share, how it
//! is described, and how each action on it is carried out.

use std::fmt::Display;
use std::path::{Path, PathBuf};

use crate::dock;
use crate::network::{self, Credentials, NetworkShare};
use crate::system::{self, MountedDrive};
use crate::udisks::Udisks;

#[derive(Clone)]
pub enum Item {
    Drive(MountedDrive),
    Share(NetworkShare),
}

/// Where an item is mounted, and so what can be done about it.
#[derive(Debug, PartialEq)]
pub enum State {
    Undocked,
    Docked(PathBuf),
    /// Mounted where it must never be unmounted from.
    System(PathBuf),
}

/// How an operation ended: the status message, or `None` if it was not carried out
/// and there is nothing to report, as when the user cancels it.
pub type Outcome = Option<Result<String, String>>;

impl Item {
    pub fn title(&self) -> &str {
        match self {
            Item::Drive(drive) => &drive.name,
            Item::Share(share) => &share.display_name,
        }
    }

    pub fn subtitle(&self) -> String {
        match self {
            Item::Drive(drive) => match &drive.mount_point {
                Some(dir) => format!(
                    "{} \u{2022} {} \u{2022} {}",
                    drive.device,
                    dir.display(),
                    drive.fs_type
                ),
                None => format!("{} \u{2022} Not mounted", drive.device),
            },
            Item::Share(share) => share.uri.clone(),
        }
    }

    pub fn icon(&self) -> &'static str {
        let Item::Drive(drive) = self else {
            return "folder-remote-symbolic";
        };
        if drive.device.contains("nvme") {
            "drive-harddisk-solidstate-symbolic"
        } else if drive.device.contains("mmcblk") {
            "media-flash-sd-symbolic"
        } else if drive.device.contains("loop") {
            "media-optical-symbolic"
        } else {
            "drive-harddisk-symbolic"
        }
    }

    /// The badge on the row (e.g. "Local", "SMB", "NFS").
    pub fn kind(&self) -> &str {
        match self {
            Item::Drive(_) => "Local",
            Item::Share(share) => &share.protocol,
        }
    }

    /// What messages and tooltips call it.
    pub fn noun(&self) -> &'static str {
        match self {
            Item::Drive(_) => "drive",
            Item::Share(_) => "share",
        }
    }

    /// Identifies the item while an operation runs on it.
    pub fn key(&self) -> String {
        match self {
            Item::Drive(drive) => drive.device.clone(),
            Item::Share(share) => share.busy_key(),
        }
    }

    /// Total and used bytes, if known.
    pub fn usage(&self) -> Option<(u64, u64)> {
        match self {
            Item::Drive(drive) => drive.total_size.zip(drive.used_space),
            Item::Share(_) => None,
        }
    }

    pub fn state(&self) -> State {
        let (mount_point, system) = match self {
            Item::Drive(drive) => (&drive.mount_point, !drive.is_safe_to_unmount),
            Item::Share(share) => (&share.mount_point, false),
        };
        match mount_point.clone() {
            None => State::Undocked,
            Some(dir) if system => State::System(dir),
            Some(dir) => State::Docked(dir),
        }
    }

    pub fn is_permanent(&self) -> bool {
        match self {
            Item::Drive(drive) => !drive.fstab_dirs.is_empty(),
            Item::Share(share) => share.persisted,
        }
    }

    pub fn can_toggle_permanent(&self) -> bool {
        match self {
            Item::Drive(drive) => drive.can_toggle_permanent(),
            Item::Share(_) => true,
        }
    }

    /// Mount it. An SMB share asks for credentials first, over `parent`.
    pub async fn dock(&self, parent: Option<&gtk::Window>) -> Outcome {
        let (target, result) = match self {
            Item::Drive(drive) => {
                let result = async {
                    let (udisks, object) = block_object(drive).await?;
                    let dir = udisks.mount(&object).await?;
                    anyhow::Ok(format!("Docked {} at {dir}", drive.device))
                }
                .await;
                (&drive.device, result)
            }
            Item::Share(share) => {
                let creds = credentials(share, true, parent).await?;
                let result = network::mount_share(share, creds)
                    .await
                    .map(|()| format!("Docked {}", share.uri));
                (&share.uri, result)
            }
        };
        Some(result.map_err(|e| {
            failure(
                format_args!("Failed to dock {target}"),
                format_args!("Failed to dock {}", self.noun()),
                e,
            )
        }))
    }

    /// Unmount it from `dir`, where `State::Docked` says it is.
    pub async fn undock(&self, dir: &Path) -> Result<String, String> {
        let status = format_args!("Failed to undock {}", self.noun());
        match self {
            Item::Drive(drive) => {
                system::unmount_drive(dir, &drive.device, drive.uuid.as_deref())
                    .await
                    .map(|()| format!("Undocked {}", dir.display()))
                    .map_err(|e| {
                        failure(format_args!("Failed to undock {}", dir.display()), status, e)
                    })
            }
            Item::Share(share) => network::unmount_share(share)
                .await
                .map(|()| format!("Undocked {}", share.uri))
                .map_err(|e| failure(format_args!("Failed to undock {}", share.uri), status, e)),
        }
    }

    /// Turn "permanently dock" on or off. Turning it on for an SMB share asks for
    /// credentials first, over `parent`.
    pub async fn set_permanent(&self, enable: bool, parent: Option<&gtk::Window>) -> Outcome {
        let result = match self {
            Item::Drive(drive) => {
                // The fstab entry needs a mount point.
                let dir = drive.mount_point.as_ref()?;
                async {
                    let (udisks, object) = block_object(drive).await?;
                    dock::set_permanent_dock(
                        &udisks,
                        &object,
                        &dir.display().to_string(),
                        &drive.fs_type,
                        "defaults",
                        enable,
                    )
                    .await
                }
                .await
            }
            Item::Share(share) => {
                let creds = credentials(share, enable, parent).await?;
                network::set_persistent(share, creds, enable).await
            }
        };
        Some(result.map(|done| done.message).map_err(|e| {
            failure(
                "Failed to toggle permanent dock",
                "Failed to update permanent dock",
                e,
            )
        }))
    }
}

/// The UDisks2 object of `drive`, and the connection it was found on.
async fn block_object(drive: &MountedDrive) -> anyhow::Result<(Udisks, udisks2::Object)> {
    let udisks = Udisks::new().await?;
    let object = udisks
        .find_block_object(&drive.device, drive.uuid.as_deref())
        .await?;
    Ok((udisks, object))
}

/// The credentials to mount or persist `share` with: asked for, over `parent`, only
/// when the share is SMB and `wanted`. `None` if the user cancels.
async fn credentials(
    share: &NetworkShare,
    wanted: bool,
    parent: Option<&gtk::Window>,
) -> Option<Option<Credentials>> {
    let needed = wanted && share.protocol == "SMB";
    let ask = network::collect_credentials(parent);
    network::credentials_for(needed, ask).await.ok()
}

/// Log a failed operation, and word it for the Status section.
fn failure(log: impl Display, status: impl Display, error: impl Display) -> String {
    tracing::error!("{log}: {error}");
    format!("{status}: {error}")
}

/// Drives and shares for tests.
#[cfg(test)]
pub(super) mod fixtures {
    use super::*;

    pub fn drive(mount_point: Option<&str>, safe: bool) -> Item {
        Item::Drive(MountedDrive {
            device: "/dev/nvme0n1p1".to_string(),
            name: "data".to_string(),
            uuid: None,
            mount_point: mount_point.map(PathBuf::from),
            fs_type: "ext4".to_string(),
            total_size: Some(100),
            used_space: Some(40),
            is_safe_to_unmount: safe,
            fstab_dirs: Vec::new(),
        })
    }

    pub fn share(mount_point: Option<&str>, persisted: bool) -> Item {
        Item::Share(NetworkShare {
            display_name: "media".to_string(),
            uri: "smb://fileserver/media".to_string(),
            protocol: "SMB".to_string(),
            mount_point: mount_point.map(PathBuf::from),
            persisted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{drive, share};
    use super::*;

    #[test]
    fn test_state_says_what_can_be_done_with_the_mount() {
        let data = PathBuf::from("/mnt/data");
        assert_eq!(drive(None, false).state(), State::Undocked);
        assert_eq!(drive(Some("/mnt/data"), true).state(), State::Docked(data.clone()));
        assert_eq!(drive(Some("/"), false).state(), State::System("/".into()));
        assert_eq!(share(None, false).state(), State::Undocked);
        assert_eq!(share(Some("/mnt/data"), false).state(), State::Docked(data));
    }

    #[test]
    fn test_drives_and_shares_describe_themselves() {
        let mounted = drive(Some("/mnt/data"), true);
        assert_eq!(mounted.title(), "data");
        assert_eq!(mounted.subtitle(), "/dev/nvme0n1p1 \u{2022} /mnt/data \u{2022} ext4");
        assert_eq!(drive(None, false).subtitle(), "/dev/nvme0n1p1 \u{2022} Not mounted");
        assert_eq!(mounted.icon(), "drive-harddisk-solidstate-symbolic");
        assert_eq!(mounted.kind(), "Local");
        assert_eq!(mounted.key(), "/dev/nvme0n1p1");
        assert_eq!(mounted.usage(), Some((100, 40)));
        assert!(!mounted.is_permanent() && mounted.can_toggle_permanent());
        assert!(!drive(None, false).can_toggle_permanent());

        let media = share(None, true);
        assert_eq!(media.title(), "media");
        assert_eq!(media.subtitle(), "smb://fileserver/media");
        assert_eq!(media.icon(), "folder-remote-symbolic");
        assert_eq!(media.kind(), "SMB");
        assert_eq!(media.key(), "//fileserver/media");
        assert_eq!(media.usage(), None);
        assert!(media.is_permanent() && media.can_toggle_permanent());
    }
}

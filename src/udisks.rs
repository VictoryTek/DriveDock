//! Thin wrapper around the `udisks2` crate's D-Bus client.
//!
//! Covers exactly the operations DriveDock needs:
//! - `Filesystem.Mount` / `Filesystem.Unmount` for local block devices (privileged,
//!   Polkit-gated by UDisks2 itself - no manual `pkexec` needed).
//! - `Block.AddConfigurationItem` / `RemoveConfigurationItem` for "permanently dock"
//!   (fstab) persistence.
//!
//! Network shares are handled separately: discovery via GVfs
//! (`crate::network::discover`), mount/unmount/persist via the privileged helper
//! (`crate::network::mount`), because UDisks2's `Filesystem` interface only applies to
//! local block devices.

use anyhow::{anyhow, bail, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use udisks2::block::BlockProxy;
use udisks2::zbus::zvariant::{OwnedValue, Value};
use udisks2::{Client, Object};

use crate::system::local::is_critical_mount;

type FstabItem = (String, HashMap<String, OwnedValue>);

/// A thin wrapper around `udisks2::Client`.
pub struct Udisks {
    client: Client,
}

impl Udisks {
    /// Connect to the system UDisks2 D-Bus service.
    pub async fn new() -> Result<Self> {
        let client = Client::new()
            .await
            .map_err(|e| anyhow!("Failed to connect to UDisks2: {e}"))?;
        Ok(Self { client })
    }

    /// Find the UDisks2 `Object` for a local block device.
    ///
    /// Prefers matching by filesystem UUID (stable across device renumbering), and
    /// falls back to matching the raw device path (e.g. "/dev/sdb1") against each
    /// block object's `Device` property when no UUID is available.
    pub async fn find_block_object(
        &self,
        unix_device: &str,
        uuid: Option<&str>,
    ) -> Result<Object> {
        if let Some(uuid) = uuid.filter(|u| !u.is_empty()) {
            if let Some(block) = self.client.block_for_uuid(uuid).await.into_iter().next() {
                let path = block.inner().path().to_owned();
                return self
                    .client
                    .object(path)
                    .map_err(|e| anyhow!("Invalid object path: {e:?}"));
            }
        }

        // Fallback: scan all block devices for a matching `Device` path.
        for (object_path, _) in self
            .client
            .object_manager()
            .get_managed_objects()
            .await
            .map_err(|e| anyhow!("Failed to list UDisks2 objects: {e}"))?
            .into_iter()
        {
            let object = self
                .client
                .object(object_path)
                .map_err(|e| anyhow!("Invalid object path: {e:?}"))?;
            let Ok(block) = object.block().await else {
                continue;
            };
            let Ok(device_bytes) = block.device().await else {
                continue;
            };
            if bytes_to_str(&device_bytes) == unix_device {
                return Ok(object);
            }
        }

        Err(anyhow!(
            "No UDisks2 block object found for device {unix_device}"
        ))
    }

    /// Mount a local block device's filesystem. Returns the mount point path.
    pub async fn mount(&self, object: &Object) -> Result<String> {
        let filesystem = object
            .filesystem()
            .await
            .map_err(|e| anyhow!("Not a mountable filesystem: {e}"))?;
        filesystem
            .mount(HashMap::new())
            .await
            .map_err(|e| anyhow!("UDisks2 mount failed: {e}"))
    }

    /// Unmount a local block device's filesystem.
    pub async fn unmount(&self, object: &Object) -> Result<()> {
        let filesystem = object
            .filesystem()
            .await
            .map_err(|e| anyhow!("Not a mountable filesystem: {e}"))?;
        filesystem
            .unmount(HashMap::new())
            .await
            // Keep the typed error, so callers can match the D-Bus error name.
            .map_err(anyhow::Error::new)
    }

    /// Power off the physical drive behind `object` once it is safe to unplug:
    /// the drive is removable, UDisks2 says it can power off, and no other partition
    /// of it is still mounted. Returns whether it was powered off.
    pub async fn power_off_if_removable(&self, object: &Object) -> Result<bool> {
        let block = object
            .block()
            .await
            .map_err(|e| anyhow!("Not a block device: {e}"))?;
        let Ok(drive_path) = block.drive().await else {
            return Ok(false);
        };
        // "/" means the block device has no drive (loop devices, etc.).
        if drive_path.as_str() == "/" {
            return Ok(false);
        }
        let drive = self
            .client
            .object(drive_path.clone())
            .map_err(|e| anyhow!("Invalid object path: {e:?}"))?
            .drive()
            .await
            .map_err(|e| anyhow!("Not a drive: {e}"))?;
        let removable = drive.removable().await.unwrap_or(false);
        let media_removable = drive.media_removable().await.unwrap_or(true);
        let can_power_off = drive.can_power_off().await.unwrap_or(false);
        let other_mounted = self.other_partition_mounted(&drive_path, object).await;
        if !should_power_off(removable, media_removable, can_power_off, other_mounted) {
            return Ok(false);
        }
        drive
            .power_off(HashMap::new())
            .await
            .map_err(|e| anyhow!("{e}"))?;
        Ok(true)
    }

    /// Whether a block device other than `object` on the drive at `drive_path` is
    /// mounted. Unknown counts as mounted, so a drive is never powered off blindly.
    async fn other_partition_mounted(
        &self,
        drive_path: &udisks2::zbus::zvariant::OwnedObjectPath,
        object: &Object,
    ) -> bool {
        let Ok(objects) = self.client.object_manager().get_managed_objects().await else {
            return true;
        };
        for (path, _) in objects {
            if path.as_str() == object.object_path().as_str() {
                continue;
            }
            let other = match self.client.object(path) {
                Ok(other) => other,
                Err(e) => match e {},
            };
            let Ok(block) = other.block().await else {
                continue;
            };
            if block.drive().await.ok().as_ref() != Some(drive_path) {
                continue;
            }
            if let Ok(fs) = other.filesystem().await {
                if fs.mount_points().await.map_or(true, |m| !m.is_empty()) {
                    return true;
                }
            }
        }
        false
    }

    /// Add a `fstab` configuration item for this block device, so it mounts at
    /// `mount_point` on boot (via UDisks2's own privileged helper - Polkit-gated,
    /// no raw file editing).
    ///
    /// `fsname` is intentionally omitted so UDisks2 defaults it to `UUID=...`.
    pub async fn add_fstab_entry(
        &self,
        object: &Object,
        mount_point: &str,
        fs_type: &str,
        options: &str,
    ) -> Result<()> {
        let block = object
            .block()
            .await
            .map_err(|e| anyhow!("Not a block device: {e}"))?;

        let mut details: HashMap<&str, Value> = HashMap::new();
        details.insert("dir", Value::from(str_to_bytes(mount_point)));
        details.insert("type", Value::from(str_to_bytes(fs_type)));
        details.insert("opts", Value::from(str_to_bytes(options)));
        details.insert("freq", Value::from(0i32));
        details.insert("passno", Value::from(0i32));

        let item = ("fstab", details);
        block
            .add_configuration_item(&item, HashMap::new())
            .await
            .map_err(|e| anyhow!("Failed to add fstab entry: {e}"))
    }

    /// Remove every non-system `fstab` configuration item of this block device
    /// (inverse of `add_fstab_entry`), un-toggling "permanently dock".
    ///
    /// If any item's mount point is a critical system mount, nothing is removed
    /// and an error is returned.
    pub async fn remove_fstab_entry(&self, object: &Object) -> Result<()> {
        let block = object
            .block()
            .await
            .map_err(|e| anyhow!("Not a block device: {e}"))?;

        let (removable, kept) = split_removable(fstab_items(&block).await?);
        // Refuse up front: removing only part of the device's entries would be a
        // silent, partial change to /etc/fstab.
        if !kept.is_empty() {
            let dirs: Vec<String> = kept.iter().map(|d| d.display().to_string()).collect();
            bail!(
                "Not removing fstab entries: system mount {} stays",
                dirs.join(", ")
            );
        }

        for (item_type, details) in &removable {
            let details_ref: HashMap<&str, Value> = details
                .iter()
                .map(|(k, v)| (k.as_str(), Value::from(v.clone())))
                .collect();
            let item = (item_type.as_str(), details_ref);
            block
                .remove_configuration_item(&item, HashMap::new())
                .await
                .map_err(|e| {
                    anyhow!(
                        "Failed to remove fstab entry for {}: {e}",
                        item_dir(details).display()
                    )
                })?;
        }
        Ok(())
    }

    /// The mount point of each of this block device's `fstab` configuration items.
    pub async fn fstab_dirs(&self, object: &Object) -> Result<Vec<PathBuf>> {
        let block = object
            .block()
            .await
            .map_err(|e| anyhow!("Not a block device: {e}"))?;
        Ok(fstab_items(&block)
            .await?
            .into_iter()
            .map(|(_, details)| item_dir(&details))
            .collect())
    }

    /// Best-effort lookup of the filesystem label (not the display name) of a block device.
    pub async fn label_for(&self, object: &Object) -> Option<String> {
        let block = object.block().await.ok()?;
        block.id_label().await.ok().filter(|l| !l.is_empty())
    }

    /// Best-effort lookup of the filesystem UUID for a block device, used to build the
    /// NixOS `fileSystems` config snippet.
    pub async fn uuid_for(&self, object: &Object) -> Option<String> {
        let block = object.block().await.ok()?;
        block.id_uuid().await.ok().filter(|u| !u.is_empty())
    }
}

/// Power off only a removable drive that UDisks2 allows to, with nothing else mounted.
/// A card reader (`media_removable`) is skipped: its card comes out, and powering the
/// reader off would leave it gone until a reboot. GNOME's gvfs draws the same line,
/// so some USB sticks that flag their media as removable are skipped too.
fn should_power_off(
    removable: bool,
    media_removable: bool,
    can_power_off: bool,
    other_partition_mounted: bool,
) -> bool {
    removable && !media_removable && can_power_off && !other_partition_mounted
}

/// This block device's `fstab` configuration items.
async fn fstab_items(block: &BlockProxy<'_>) -> Result<Vec<FstabItem>> {
    let configuration = block
        .configuration()
        .await
        .map_err(|e| anyhow!("Failed to read configuration: {e}"))?;
    Ok(configuration
        .into_iter()
        .filter(|(ty, _)| ty == "fstab")
        .collect())
}

/// The `dir` (mount point) of an fstab item, empty if missing.
fn item_dir(details: &HashMap<String, OwnedValue>) -> PathBuf {
    let dir = details
        .get("dir")
        .and_then(|value| Vec::<u8>::try_from(value.clone()).ok())
        .unwrap_or_default();
    PathBuf::from(bytes_to_str(&dir))
}

/// Split items into those safe to remove and the mount points of system ones to keep.
fn split_removable(items: Vec<FstabItem>) -> (Vec<FstabItem>, Vec<PathBuf>) {
    let mut removable = Vec::new();
    let mut kept = Vec::new();
    for item in items {
        let dir = item_dir(&item.1);
        if is_critical_mount(&dir) {
            kept.push(dir);
        } else {
            removable.push(item);
        }
    }
    (removable, kept)
}

fn str_to_bytes(s: &str) -> Vec<u8> {
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    bytes
}

fn bytes_to_str(bytes: &[u8]) -> String {
    let trimmed = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    String::from_utf8_lossy(trimmed).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_power_off_needs_every_condition() {
        assert!(should_power_off(true, false, true, false));
        assert!(!should_power_off(false, false, true, false));
        assert!(!should_power_off(true, true, true, false), "card reader");
        assert!(!should_power_off(true, false, false, false));
        assert!(!should_power_off(true, false, true, true));
    }

    fn item(dir: &str) -> FstabItem {
        let mut details = HashMap::new();
        let value = Value::from(str_to_bytes(dir));
        details.insert("dir".to_string(), value.try_to_owned().unwrap());
        ("fstab".to_string(), details)
    }

    #[test]
    fn test_split_removable_takes_every_non_system_item() {
        let (removable, kept) = split_removable(vec![item("/mnt/a"), item("/mnt/b")]);
        assert_eq!(removable.len(), 2);
        assert!(kept.is_empty());
    }

    #[test]
    fn test_split_removable_keeps_system_mounts() {
        let (removable, kept) = split_removable(vec![item("/mnt/a"), item("/home"), item("/mnt/b")]);
        assert_eq!(removable.len(), 2);
        assert_eq!(kept, vec![PathBuf::from("/home")]);
    }
}

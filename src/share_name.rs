//! Naming a share on disk, shared by the GUI and the privileged mount helper (which
//! includes this file by path). `std` only, so the helper stays free of GTK/gio/glib.

/// Sanitize an arbitrary share name into the slug used for its mount point
/// (`/mnt/<slug>`), credentials filename and fstab tag: lowercase ASCII
/// alphanumerics, `-`, and `_` only; everything else is dropped. A non-empty name
/// with nothing left (e.g. "Фото") gets `share-<64-bit hash of the name>`, so it still has a
/// stable, distinct slug. An empty name stays empty. Slugs are idempotent.
pub fn slugify(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if slug.is_empty() && !name.is_empty() {
        return format!("share-{:016x}", name_hash(name));
    }
    slug
}

/// FNV-1a: a fixed algorithm, so the GUI and the helper always agree.
pub fn name_hash(name: &str) -> u64 {
    name.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

/// The source of another share or disk that uses `slug`, if any: one mounted or listed
/// in fstab at `mount_point`, or an fstab line tagged `# drivedock:<slug>`, going by
/// the given `/proc/mounts` and `/etc/fstab` contents. `source` itself, and systemd's automount
/// placeholders, do not count.
pub fn source_using_slug(
    proc_mounts: &str,
    fstab: &str,
    slug: &str,
    mount_point: &str,
    source: &str,
) -> Option<String> {
    let tag = format!("# drivedock:{slug}");
    proc_mounts
        .lines()
        .chain(fstab.lines())
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let (other, dir, fs_type) = (fields.next()?, fields.next()?, fields.next()?);
            // Compared as paths: fstab may write `/mnt/name/`.
            let uses_slug = std::path::Path::new(dir) == std::path::Path::new(mount_point)
                || line.ends_with(&tag);
            (uses_slug && fs_type != "autofs").then(|| other.replace("\\040", " "))
        })
        .find(|other| other != source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slugify() {
        assert_eq!(slugify("media-fileserver"), "media-fileserver");
        assert_eq!(slugify("Media Fileserver!"), "mediafileserver");
        assert_eq!(slugify("../etc/passwd"), "etcpasswd");
        assert_eq!(slugify("Backup_2 Café"), "backup_2caf");
    }

    #[test]
    fn test_slugify_falls_back_for_names_without_ascii() {
        let slug = slugify("Фото");
        assert!(slug.starts_with("share-") && slug.len() > "share-".len());
        assert_eq!(slug, slugify("Фото"), "stable");
        assert_ne!(slug, slugify("Музыка"), "distinct");
        assert_eq!(slugify(&slug), slug, "idempotent");
        assert!(slugify("!!!").starts_with("share-"));
        assert_eq!(slugify(""), "");
    }

    #[test]
    fn test_source_using_slug() {
        let mounts = "//nas1/media /mnt/media cifs rw 0 0\nsystemd-1 /mnt/tv autofs rw 0 0\n";
        let fstab = "UUID=1 /mnt/disk/ ext4 defaults 0 2\n//nas1/My\\040Music /mnt/x cifs _netdev 0 0  # drivedock:music\n";
        let using = |slug: &str, source: &str| {
            source_using_slug(mounts, fstab, slug, &format!("/mnt/{slug}"), source)
        };
        assert_eq!(
            using("media", "//nas2/media").as_deref(),
            Some("//nas1/media")
        );
        assert_eq!(using("media", "//nas1/media"), None, "its own entry");
        assert_eq!(using("disk", "//nas/disk").as_deref(), Some("UUID=1"));
        assert_eq!(
            using("music", "//nas2/My Music").as_deref(),
            Some("//nas1/My Music")
        );
        assert_eq!(using("tv", "//nas/tv"), None, "automount placeholder");
        assert_eq!(using("music2", "//nas/x"), None);
    }
}

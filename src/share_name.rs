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
        // FNV-1a: fixed algorithm, so the GUI and the helper always agree.
        let hash = name.bytes().fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
        });
        return format!("share-{hash:016x}");
    }
    slug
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
}

//! Naming a share on disk, shared by the GUI and the privileged mount helper (which
//! includes this file by path). `std` only, so the helper stays free of GTK/gio/glib.

/// Sanitize an arbitrary share name into the slug used for its mount point
/// (`/mnt/<slug>`), credentials filename and fstab tag: lowercase ASCII
/// alphanumerics, `-`, and `_` only; everything else is dropped.
pub fn slugify(name: &str) -> String {
    name.chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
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
}

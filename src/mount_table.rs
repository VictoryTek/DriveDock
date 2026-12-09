//! Reading `/proc/mounts`, shared by the GUI and the privileged mount helper (which
//! includes this file by path). `std` only, so the helper stays free of GTK/gio/glib.

/// The `(source, mount point)` of each `cifs`/`smb3`/`nfs` mount in a `/proc/mounts`
/// snapshot, with the kernel's escapes decoded.
pub fn network_mounts(proc_mounts: &str) -> impl Iterator<Item = (String, String)> + '_ {
    const NETWORK_FS_TYPES: &[&str] = &["cifs", "smb3", "nfs", "nfs4"];
    proc_mounts.lines().filter_map(|line| {
        // The kernel escapes space and tab inside a field; any other whitespace (e.g.
        // U+3000 in a share name) is part of the field.
        let mut fields = line.split([' ', '\t']);
        let (source, dir, fs_type) = (fields.next()?, fields.next()?, fields.next()?);
        NETWORK_FS_TYPES
            .contains(&fs_type)
            .then(|| (unescape_octal(source), unescape_octal(dir)))
    })
}

/// The contents of `/proc/mounts`. Invalid UTF-8 is replaced rather than failing, so
/// one oddly named mount does not hide every other one.
pub fn read_proc_mounts() -> std::io::Result<String> {
    let bytes = std::fs::read("/proc/mounts")?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Decode the `\NNN` octal escapes in a `/proc/mounts` field. A backslash not
/// followed by three octal digits of one byte is kept as it is.
fn unescape_octal(field: &str) -> String {
    let mut decoded = Vec::with_capacity(field.len());
    let mut rest = field.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        match (byte, tail) {
            (b'\\', [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', after @ ..]) => {
                decoded.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                rest = after;
            }
            _ => {
                decoded.push(byte);
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_network_mounts_recognises_kernel_network_types() {
        // The kernel registers `cifs` and `smb3`; there is no `cifs2`.
        let proc_mounts = "//fs/a /mnt/a cifs rw 0 0\n\
             //fs/b /mnt/b smb3 rw 0 0\n\
             fs:/c /mnt/c nfs rw 0 0\n\
             fs:/d /mnt/d nfs4 rw 0 0\n\
             //fs/e /mnt/e cifs2 rw 0 0\n";
        let dirs: Vec<_> = network_mounts(proc_mounts).map(|(_, dir)| dir).collect();
        assert_eq!(dirs, ["/mnt/a", "/mnt/b", "/mnt/c", "/mnt/d"]);
    }

    #[test]
    fn test_network_mounts_decodes_kernel_escapes() {
        // Spaces, tabs and backslashes come out of the kernel as octal; non-ASCII does not.
        let proc_mounts = "//fs/My\\040Share /mnt/myshare cifs rw 0 0\n\
             fs:/a\\011b\\134c /mnt/a\\040b nfs4 rw 0 0\n\
             //fs/Café\u{3000}x /mnt/cafe cifs rw 0 0\n\
             fs:/bad\\04\\9ab\\777 /mnt/bad nfs rw 0 0\n\
             /dev/sda1 / ext4 rw 0 0\n";
        let mounts: Vec<_> = network_mounts(proc_mounts).collect();
        let expected = [
            ("//fs/My Share", "/mnt/myshare"),
            ("fs:/a\tb\\c", "/mnt/a b"),
            ("//fs/Café\u{3000}x", "/mnt/cafe"),
            ("fs:/bad\\04\\9ab\\777", "/mnt/bad"),
        ]
        .map(|(source, dir)| (source.to_string(), dir.to_string()));
        assert_eq!(mounts, expected);
    }
}

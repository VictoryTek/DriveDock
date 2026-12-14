pub mod fstab;
pub mod nixos;

use std::path::Path;

/// Detected host OS, relevant to "permanently dock" persistence semantics (NixOS regenerates `/etc/fstab` wholesale on every
/// `nixos-rebuild`, so a UDisks2 fstab write alone does not survive it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    NixOs,
    OtherLinux,
}

/// Detect whether we're running on NixOS, via the standard `/etc/NIXOS` marker file.
pub fn detect_os() -> Os {
    if Path::new("/etc/NIXOS").exists() {
        Os::NixOs
    } else {
        Os::OtherLinux
    }
}

/// Result of toggling "permanently dock" - carries an OS-specific
/// status message for display in the UI's Status section.
pub struct DockResult {
    pub message: String,
    /// The part of `message` to copy, when there is one: the NixOS config snippet.
    pub snippet: Option<String>,
}

/// The status message after toggling "permanently dock", for local drives and network
/// shares alike. Enabling on NixOS shows `nixos_snippet`, which differs between the two.
pub fn status_message(
    os: Os,
    enable: bool,
    mount_point: &str,
    nixos_snippet: impl FnOnce() -> DockResult,
) -> DockResult {
    let plain = |message: String| DockResult { message, snippet: None };
    match (os, enable) {
        (Os::NixOs, true) => nixos_snippet(),
        (Os::NixOs, false) => plain(format!(
            "\"{mount_point}\" will no longer mount automatically after a plain reboot. \
             If you added a `fileSystems.\"{mount_point}\"` block to your NixOS configuration, \
             remove it there too and run nixos-rebuild for the change to fully take effect."
        )),
        (Os::OtherLinux, true) => plain(format!(
            "\"{mount_point}\" will now mount automatically at boot (fstab entry added)."
        )),
        (Os::OtherLinux, false) => plain(format!(
            "\"{mount_point}\" will no longer mount automatically at boot (fstab entry removed)."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_status_message() {
        let message = |os, enable| status_message(os, enable, "/mnt/media", || DockResult {
                message: "snippet".into(),
                snippet: Some("snippet".into()),
            });

        assert_eq!(message(Os::NixOs, true).snippet.as_deref(), Some("snippet"));
        assert_eq!(message(Os::NixOs, false).snippet, None);
        assert_eq!(message(Os::OtherLinux, true).snippet, None);
        let message = |os, enable| message(os, enable).message;
        assert_eq!(message(Os::NixOs, true), "snippet");
        assert_eq!(
            message(Os::NixOs, false),
            "\"/mnt/media\" will no longer mount automatically after a plain reboot. \
             If you added a `fileSystems.\"/mnt/media\"` block to your NixOS configuration, \
             remove it there too and run nixos-rebuild for the change to fully take effect."
        );
        assert_eq!(
            message(Os::OtherLinux, true),
            "\"/mnt/media\" will now mount automatically at boot (fstab entry added)."
        );
        assert_eq!(
            message(Os::OtherLinux, false),
            "\"/mnt/media\" will no longer mount automatically at boot (fstab entry removed)."
        );
    }
}

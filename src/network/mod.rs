pub mod discover;
pub mod mount;

// Re-export main types and functions
pub use discover::{scan_network_shares, share_from_address, NetworkShare};
// `Credentials` is part of the public API (what `collect_credentials` returns)
// even though callers currently only bind it via `let`/type inference, not by name.
#[allow(unused_imports)]
pub use mount::{
    collect_credentials, connect_check, credentials_for, mount_share, set_persistent,
    unmount_share, Connect, Credentials, ShareOptions,
};

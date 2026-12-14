//! Remembering an SMB share's login in the Secret Service keyring (GNOME Keyring,
//! KWallet, ...), per user. Separate from the helper's root-owned credentials file: the
//! keyring only saves the user from typing the login again; the helper still gets it
//! from the request, as before.

use anyhow::{anyhow, Context, Result};
use std::future::Future;

use crate::network::mount::{Cancelled, Credentials};
use crate::network::NetworkShare;

/// What the user typed into the credentials dialog.
pub struct Entered {
    pub credentials: Credentials,
    /// Save it in the keyring once it has worked.
    pub remember: bool,
}

/// Where the login for an operation came from, which decides what follows it.
#[derive(Debug, PartialEq, Eq)]
pub enum Origin {
    /// From the keyring, with no dialog.
    Saved,
    /// From the dialog.
    Typed { remember: bool },
}

pub struct Login {
    pub credentials: Credentials,
    pub origin: Origin,
}

/// The login to run an operation on an SMB share with. A saved one is used as is;
/// otherwise `ask` is awaited. `Ok(None)` means no login is `needed`.
pub async fn login_for(
    needed: bool,
    saved: impl Future<Output = Option<Credentials>>,
    ask: impl Future<Output = Result<Entered, Cancelled>>,
) -> Result<Option<Login>, Cancelled> {
    if !needed {
        return Ok(None);
    }
    if let Some(credentials) = saved.await {
        return Ok(Some(Login { credentials, origin: Origin::Saved }));
    }
    let entered = ask.await?;
    Ok(Some(Login {
        credentials: entered.credentials,
        origin: Origin::Typed { remember: entered.remember },
    }))
}

/// The keyring attributes that find `share`'s item: its mount source, lower-cased, as
/// host and share names are not case-sensitive.
fn attributes(share: &NetworkShare) -> Result<[(&'static str, String); 2]> {
    let source = crate::network::discover::mount_source_from_uri(&share.uri)
        .ok_or_else(|| anyhow!("{} has no mount source", share.uri))?;
    Ok([("application", "drivedock".to_string()), ("source", source.to_lowercase())])
}

/// The keyring, unlocked (this may prompt the user) so items can be read and written.
async fn open() -> Result<oo7::Keyring> {
    let keyring = oo7::Keyring::new().await.context("opening the keyring")?;
    if keyring.is_locked().await.context("checking the keyring")? {
        keyring.unlock().await.context("unlocking the keyring")?;
    }
    Ok(keyring)
}

fn encode(credentials: &Credentials) -> Result<String> {
    Ok(serde_json::to_string(credentials)?)
}

fn decode(secret: &str) -> Result<Credentials> {
    Ok(serde_json::from_str(secret)?)
}

/// The login saved for `share`. Any trouble (no keyring service, locked and dismissed,
/// unreadable item) is logged and reads as "none", so the dialog is asked instead.
pub async fn saved(share: &NetworkShare) -> Option<Credentials> {
    match find(share).await {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!("Could not read the saved login for {}: {e:#}", share.uri);
            None
        }
    }
}

async fn find(share: &NetworkShare) -> Result<Option<Credentials>> {
    let attributes = attributes(share)?;
    let keyring = open().await?;
    let items = keyring.search_items(&attributes).await.context("searching the keyring")?;
    let Some(item) = items.first() else {
        return Ok(None);
    };
    let secret = item.secret().await.context("reading the saved login")?;
    let text = secret.as_str().ok_or_else(|| anyhow!("the saved login is not text"))?;
    decode(text).map(Some)
}

/// Save `credentials` for `share`, replacing an earlier one.
pub async fn remember(share: &NetworkShare, credentials: &Credentials) -> Result<()> {
    let attributes = attributes(share)?;
    let keyring = open().await?;
    let label = format!("DriveDock: {}", share.uri);
    keyring
        .create_item(&label, &attributes, oo7::Secret::text(encode(credentials)?), true)
        .await
        .context("saving the login")
}

/// Remove the login saved for `share`, if any.
pub async fn forget(share: &NetworkShare) -> Result<()> {
    let attributes = attributes(share)?;
    let keyring = open().await?;
    keyring.delete(&attributes).await.context("removing the saved login")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};

    fn ana() -> Credentials {
        Credentials {
            username: "ana".to_string(),
            password: "pw".to_string(),
            domain: "HOME".to_string(),
        }
    }

    fn run(
        needed: bool,
        saved: Option<Credentials>,
        ask: Result<Entered, Cancelled>,
    ) -> Result<Option<Login>, Cancelled> {
        glib::MainContext::new().block_on(login_for(needed, ready(saved), ready(ask)))
    }

    fn typed(remember: bool) -> Result<Entered, Cancelled> {
        Ok(Entered { credentials: ana(), remember })
    }

    #[test]
    fn test_a_saved_login_skips_the_dialog() {
        let login = glib::MainContext::new()
            .block_on(login_for(true, ready(Some(ana())), pending()))
            .unwrap()
            .unwrap();
        assert_eq!(login.origin, Origin::Saved);
        assert_eq!(login.credentials.username, "ana");
    }

    #[test]
    fn test_without_a_saved_login_the_dialog_decides_whether_to_remember() {
        let origin = |remember| run(true, None, typed(remember)).unwrap().unwrap().origin;
        assert_eq!(origin(true), Origin::Typed { remember: true });
        assert_eq!(origin(false), Origin::Typed { remember: false });
    }

    #[test]
    fn test_cancelling_is_not_a_guest_mount() {
        assert!(matches!(run(true, None, Err(Cancelled)), Err(Cancelled)));
    }

    #[test]
    fn test_no_login_is_asked_or_read_when_not_needed() {
        let none = glib::MainContext::new()
            .block_on(login_for(false, pending(), pending()))
            .unwrap();
        assert!(none.is_none());
    }

    #[test]
    fn test_attributes_ignore_case_and_scheme() {
        let share = |uri: &str| NetworkShare {
            display_name: "x".to_string(),
            uri: uri.to_string(),
            protocol: "SMB".to_string(),
            mount_point: None,
            persisted: false,
        };
        let a = attributes(&share("smb://NAS/Media")).unwrap();
        assert_eq!(a, attributes(&share("smb://nas/media")).unwrap());
        assert_eq!(a[1].1, "//nas/media");
        assert!(attributes(&share("dav://nas/x")).is_err());
    }

    #[test]
    fn test_credentials_round_trip_through_the_secret() {
        let back = decode(&encode(&ana()).unwrap()).unwrap();
        assert_eq!((back.username.as_str(), back.password.as_str(), back.domain.as_str()),
                   ("ana", "pw", "HOME"));
        assert!(decode("not json").is_err());
    }
}

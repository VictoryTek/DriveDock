//! The dialog for connecting to a share by typing its address.

use adw::prelude::*;
use libadwaita as adw;

use crate::network::{self, NetworkShare};

const PROMPT: &str = "Enter the address of an SMB or NFS share.";

/// A dialog that calls `on_connect` with the share at the address typed into it, and the
/// row the address is typed into.
pub fn address_dialog(
    on_connect: impl Fn(NetworkShare) + 'static,
) -> (adw::AlertDialog, adw::EntryRow) {
    let dialog = adw::AlertDialog::builder()
        .heading("Connect to Share")
        .body(PROMPT)
        .build();

    let entry = adw::EntryRow::builder()
        .title("Address, e.g. smb://nas.local/media")
        .input_purpose(gtk::InputPurpose::Url)
        .activates_default(true)
        .build();
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(vec!["boxed-list".to_string()])
        .build();
    list.append(&entry);
    dialog.set_extra_child(Some(&list));

    dialog.add_response("cancel", "Cancel");
    dialog.add_response("connect", "Connect");
    dialog.set_default_response(Some("connect"));
    dialog.set_close_response("cancel");
    dialog.set_response_appearance("connect", adw::ResponseAppearance::Suggested);
    dialog.set_response_enabled("connect", false);

    let dialog_weak = dialog.downgrade();
    entry.connect_changed(move |entry| {
        let Some(dialog) = dialog_weak.upgrade() else {
            return;
        };
        let text = entry.text();
        let share = network::share_from_address(&text);
        dialog.set_response_enabled("connect", share.is_ok());
        match share {
            Err(reason) if !text.is_empty() => dialog.set_body(reason),
            _ => dialog.set_body(PROMPT),
        }
    });

    let typed = entry.clone();
    dialog.connect_response(None, move |_, response| {
        if response != "connect" {
            return;
        }
        if let Ok(share) = network::share_from_address(&typed.text()) {
            on_connect(share);
        }
    });

    (dialog, entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn test_connect_is_offered_only_for_a_dockable_address() {
        crate::ui::gtk_test(|| {
            adw::init().unwrap();
            let chosen = Rc::new(RefCell::new(Vec::new()));
            let recorded = chosen.clone();
            let (dialog, entry) =
                address_dialog(move |share| recorded.borrow_mut().push(share.uri));

            assert!(!dialog.is_response_enabled("connect"));
            entry.set_text("ftp://nas/media");
            assert!(!dialog.is_response_enabled("connect"));
            assert_eq!(dialog.body(), "Only smb:// and nfs:// shares can be docked");
            entry.set_text("smb://nas/media");
            assert!(dialog.is_response_enabled("connect"));

            dialog.emit_by_name::<()>("response", &[&"cancel"]);
            assert!(chosen.borrow().is_empty());
            dialog.emit_by_name::<()>("response", &[&"connect"]);
            assert_eq!(*chosen.borrow(), ["smb://nas/media"]);
        });
    }
}

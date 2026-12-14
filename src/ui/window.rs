use gtk::prelude::*;
use gtk::glib;
use libadwaita as adw;
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use crate::dock::DockResult;
use crate::network;
use crate::system;
use crate::ui::connect::{address_dialog, share_option_checks};
use crate::ui::item::{Item, State};
use crate::ui::refresh::{Busy, DriveRows, Refresher};

/// How long volume and mount changes must stop arriving before the list refreshes.
const REFRESH_DELAY: Duration = Duration::from_millis(500);

/// Main application window
///
/// DriveDock's narrowed scope: list local drives + network shares, mount ("dock"),
/// unmount ("undock"), and a per-item "permanently dock" toggle. The window has two
/// sections:
/// 1. Drives - local drives and network shares in a single list, each row tagged
///    with a kind badge (Local / SMB / NFS / ...).
/// 2. Status - feedback from the most recent operation, including the NixOS
///    config-snippet guidance when relevant.
pub struct Window {
    pub window: adw::ApplicationWindow,
}

thread_local! {
    /// The options ticked on each share row, by row key. Rows are rebuilt on every
    /// refresh, so the choice lives here rather than in the row.
    static CHOSEN: RefCell<std::collections::HashMap<String, Rc<Cell<network::ShareOptions>>>> =
        RefCell::default();
}

/// The options ticked for the row `key`, shared by every rebuild of that row.
fn chosen_options(key: &str) -> Rc<Cell<network::ShareOptions>> {
    CHOSEN.with(|all| all.borrow_mut().entry(key.to_string()).or_default().clone())
}

/// Call `on_toggle` when a "permanently dock" box is ticked or unticked, handing it
/// a `revert` that puts the box back if the operation fails.
fn connect_permanent_toggle(
    check: &gtk::CheckButton,
    on_toggle: impl Fn(&gtk::CheckButton, Box<dyn FnOnce()>) + 'static,
) {
    let reverting = Rc::new(Cell::new(false));
    check.connect_toggled(move |check| {
        if reverting.get() {
            return;
        }
        let previous = !check.is_active();
        let check_clone = check.clone();
        let reverting = reverting.clone();
        let revert = move || {
            reverting.set(true);
            check_clone.set_active(previous);
            reverting.set(false);
        };
        on_toggle(check, Box::new(revert));
    });
}

/// Disable the row holding `control` and mark `key` busy, as an operation starts, so
/// that nothing else on the row can start one until the refresh that follows it.
fn claim_row(control: &impl IsA<gtk::Widget>, refresher: &Refresher, key: &str) -> Busy {
    if let Some(row) = control.ancestor(adw::ActionRow::static_type()) {
        row.set_sensitive(false);
    }
    refresher.busy(key)
}

/// Handle to the Status section's message widgets, cloned into async closures so
/// any Dock/Undock/permanent-toggle action can report back to the user.
#[derive(Clone)]
struct StatusHandle {
    icon: gtk::Image,
    /// Replaces `icon` while an operation runs.
    spinner: gtk::Spinner,
    label: gtk::Label,
    /// Copies `snippet`; shown only while the message carries one.
    copy: gtk::Button,
    snippet: Rc<RefCell<Option<String>>>,
    /// Operations started with `working` and not yet `done`.
    running: Rc<Cell<usize>>,
}

impl StatusHandle {
    fn new() -> Self {
        let copy = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text("Copy the NixOS config snippet")
            .valign(gtk::Align::Start)
            .css_classes(["flat"])
            .visible(false)
            .build();
        let handle = Self {
            icon: gtk::Image::from_icon_name("emblem-ok-symbolic"),
            spinner: gtk::Spinner::builder().visible(false).valign(gtk::Align::Start).build(),
            label: gtk::Label::new(None),
            copy,
            snippet: Rc::default(),
            running: Rc::default(),
        };
        let snippet = handle.snippet.clone();
        handle.copy.connect_clicked(move |button| {
            if let Some(text) = snippet.borrow().as_deref() {
                button.clipboard().set_text(text);
            }
        });
        handle
    }

    /// Show `message` with a spinner until the next message replaces it.
    fn working(&self, message: &str) {
        self.running.set(self.running.get() + 1);
        self.show("emblem-ok-symbolic", message, None);
        self.icon.set_visible(false);
        self.spinner.set_visible(true);
        self.spinner.start();
    }

    /// An operation started with `working` has ended; call before reporting its result.
    fn done(&self) {
        self.running.set(self.running.get().saturating_sub(1));
    }

    fn show(&self, icon: &str, message: &str, snippet: Option<String>) {
        let working = self.running.get() > 0;
        self.spinner.set_visible(working);
        self.icon.set_visible(!working);
        if working {
            self.spinner.start();
        } else {
            self.spinner.stop();
        }
        self.icon.set_icon_name(Some(icon));
        self.label.set_label(message);
        self.copy.set_visible(snippet.is_some());
        *self.snippet.borrow_mut() = snippet;
    }

    fn set_ok(&self, message: &str) {
        self.show("emblem-ok-symbolic", message, None);
    }

    fn set_error(&self, message: &str) {
        self.show("dialog-error-symbolic", message, None);
    }

    /// Report a finished "permanently dock" toggle, with a copy button for its snippet.
    fn report_dock(&self, result: Result<DockResult, String>) {
        match result {
            Ok(done) => self.show("emblem-ok-symbolic", &done.message, done.snippet),
            Err(message) => self.set_error(&message),
        }
    }

    fn report(&self, result: Result<String, String>) {
        match result {
            Ok(message) => self.set_ok(&message),
            Err(message) => self.set_error(&message),
        }
    }
}

impl Window {
    /// Create a new DriveDock window
    pub fn new(app: &adw::Application) -> Self {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("DriveDock")
            .default_width(800)
            .default_height(600)
            .build();

        let content = Self::build_content();
        window.set_content(Some(&content));

        Self { window }
    }

    /// Build the main content layout: header bar + Drives section + Status section.
    fn build_content() -> gtk::Widget {
        let toolbar_view = adw::ToolbarView::new();

        let header_bar = adw::HeaderBar::new();
        let refresh_btn = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text("Refresh drives and shares")
            .build();
        header_bar.pack_end(&refresh_btn);
        let connect_btn = gtk::Button::builder()
            .icon_name("network-server-symbolic")
            .tooltip_text("Connect to a share by address")
            .build();
        header_bar.pack_start(&connect_btn);
        toolbar_view.add_top_bar(&header_bar);

        let main_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(0)
            .build();

        let clamp = adw::Clamp::builder()
            .maximum_size(1000)
            .tightening_threshold(600)
            .child(&main_box)
            .build();

        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .child(&clamp)
            .vexpand(true)
            .build();

        toolbar_view.set_content(Some(&scrolled));

        let (status_widget, status) = Self::build_status_section();

        let drives_group = Self::build_drives_section();
        main_box.append(&drives_group);
        main_box.append(&status_widget);

        let placeholder = adw::ActionRow::builder()
            .title("No drives or shares found")
            .subtitle("Connect a drive or scan again once a network share is available")
            .build();
        placeholder.add_prefix(&gtk::Image::from_icon_name("drive-harddisk-symbolic"));
        let rows = Rc::new(DriveRows::new(drives_group, placeholder.upcast()));
        // Local and network scans refresh separately: a network scan can be slow.
        let local = {
            let rows = rows.clone();
            let status = status.clone();
            Refresher::new(REFRESH_DELAY, move |refresher| {
                let rows = rows.clone();
                let status = status.clone();
                async move { Self::refresh_local(&rows, &status, &refresher).await }
            })
        };
        let button = refresh_btn.clone();
        // Shares connected to by address, listed until the window closes.
        let typed: Rc<RefCell<Vec<network::NetworkShare>>> = Default::default();
        let network_status = status.clone();
        let network_typed = typed.clone();
        let network = Refresher::new(REFRESH_DELAY, move |refresher| {
            let rows = rows.clone();
            let status = network_status.clone();
            let typed = network_typed.clone();
            let button = button.clone();
            async move {
                button.set_sensitive(false);
                // Cloned: a share can be typed while the scan runs.
                let typed = typed.borrow().clone();
                Self::refresh_network(&rows, &typed, &status, &refresher).await;
                button.set_sensitive(true);
            }
        });
        local.now();
        network.now();

        // The closure also keeps the monitor alive: GIO stops emitting once its last
        // reference is dropped. The monitor is shared, so a closed window disconnects.
        let (monitor, handlers) = Self::watch_volumes(&local);
        let handlers = RefCell::new(handlers);
        toolbar_view.connect_destroy(move |_| {
            for handler in handlers.take() {
                monitor.disconnect(handler);
            }
        });

        let share_refresher = network.clone();
        connect_btn.connect_clicked(move |button| {
            let typed = typed.clone();
            let refresher = share_refresher.clone();
            let status = status.clone();
            let parent = button.root().and_downcast::<gtk::Window>();
            let dock_parent = parent.clone();
            let (dialog, _) = address_dialog(move |share, options| {
                Self::connect_share(share, options, &typed, &refresher, dock_parent.clone(), &status);
            });
            dialog.present(parent.as_ref());
        });

        refresh_btn.connect_clicked(move |_| {
            local.now();
            network.now();
        });

        toolbar_view.upcast()
    }

    /// Refresh the local rows when drives are plugged in, removed, mounted or unmounted.
    /// Share rows are left to the button and their own operations: scanning them is slow.
    fn watch_volumes(refresher: &Refresher) -> (gio::VolumeMonitor, Vec<glib::SignalHandlerId>) {
        let monitor = gio::VolumeMonitor::get();
        macro_rules! refresh_on {
            ($($connect:ident),*) => {vec![$({
                let refresher = refresher.clone();
                monitor.$connect(move |_, _| refresher.soon())
            }),*]};
        }
        let handlers = refresh_on!(
            connect_volume_added,
            connect_volume_removed,
            connect_volume_changed,
            connect_mount_added,
            connect_mount_removed,
            connect_mount_changed
        );
        (monitor, handlers)
    }

    /// Build the (initially empty) Drives section.
    fn build_drives_section() -> adw::PreferencesGroup {
        adw::PreferencesGroup::builder()
            .title("Drives")
            .description("Local drives and network shares")
            .margin_top(24)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build()
    }

    /// Build the Status section: a single feedback row updated in place after every
    /// operation (mount, unmount, permanent-dock toggle, etc).
    fn build_status_section() -> (gtk::Widget, StatusHandle) {
        let group = adw::PreferencesGroup::builder()
            .title("Status")
            .description("Operation messages and feedback")
            .margin_top(12)
            .margin_bottom(24)
            .margin_start(12)
            .margin_end(12)
            .build();

        let status_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .margin_top(8)
            .margin_bottom(8)
            .margin_start(8)
            .margin_end(8)
            .build();

        let status = StatusHandle::new();
        status.icon.set_valign(gtk::Align::Start);
        status
            .label
            .set_label("Ready \u{2014} DriveDock is ready to manage your drives and shares");
        status.label.set_wrap(true);
        status.label.set_xalign(0.0);
        status.label.set_selectable(true);
        status.label.set_hexpand(true);

        status_box.append(&status.icon);
        status_box.append(&status.spinner);
        status_box.append(&status.label);
        status_box.append(&status.copy);
        group.add(&status_box);

        (group.upcast(), status)
    }

    /// Repopulate the local drive rows. Call it through its `Refresher`.
    async fn refresh_local(rows: &DriveRows, status: &StatusHandle, refresher: &Refresher) {
        let mut local: Vec<gtk::Widget> = Vec::new();
        match system::list_local_drives().await {
            Ok(drives) => {
                for drive in drives {
                    let item = Item::Drive(drive);
                    let row = Self::create_row(item, refresher.clone(), status.clone());
                    local.push(row.upcast());
                }
            }
            Err(e) => {
                tracing::error!("Failed to list local drives: {e}");
                status.set_error(&format!("Failed to list local drives: {e}"));
            }
        }
        rows.show_local(local);
    }

    /// Repopulate the network share rows. Call it through its `Refresher`.
    async fn refresh_network(
        rows: &DriveRows,
        typed: &[network::NetworkShare],
        status: &StatusHandle,
        refresher: &Refresher,
    ) {
        let mut network: Vec<gtk::Widget> = Vec::new();
        match network::scan_network_shares(typed).await {
            Ok(scan) => {
                if !scan.problems.is_empty() {
                    status.set_error(&scan.problems.join("\n"));
                }
                for share in scan.shares {
                    let item = Item::Share(share);
                    let row = Self::create_row(item, refresher.clone(), status.clone());
                    network.push(row.upcast());
                }
            }
            Err(e) => {
                tracing::error!("Failed to scan network shares: {e}");
                status.set_error(&format!("Failed to scan network shares: {e}"));
            }
        }
        rows.show_network(network);
    }

    /// Small "kind" badge shown as a row suffix (e.g. "Local", "SMB", "NFS").
    fn kind_badge(text: &str) -> gtk::Label {
        gtk::Label::builder()
            .label(text)
            .css_classes(vec!["caption".to_string(), "dim-label".to_string()])
            .valign(gtk::Align::Center)
            .build()
    }

    /// A row button that opens `mount_point` in the file manager.
    fn open_button(mount_point: &Path, status: StatusHandle) -> gtk::Button {
        let button = gtk::Button::builder()
            .icon_name("folder-open-symbolic")
            .tooltip_text("Open in Files")
            .valign(gtk::Align::Center)
            .css_classes(vec!["flat".to_string()])
            .build();

        let mount_point = mount_point.to_path_buf();
        button.connect_clicked(move |button| {
            let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&mount_point)));
            let parent = button.root().and_downcast::<gtk::Window>();
            let mount_point = mount_point.clone();
            let status = status.clone();
            launcher.launch(parent.as_ref(), gio::Cancellable::NONE, move |result| {
                match result {
                    Ok(()) => {}
                    // The user closed the "open with" chooser.
                    Err(e) if e.matches(gtk::DialogError::Dismissed) => {}
                    Err(e) => {
                        tracing::error!("Failed to open {}: {e}", mount_point.display());
                        status.set_error(&format!(
                            "Failed to open {}: {e}",
                            mount_point.display()
                        ));
                    }
                }
            });
        });

        button
    }

    /// A row for a local drive or a network share.
    fn create_row(item: Item, refresher: Refresher, status: StatusHandle) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(item.title())
            .subtitle(item.subtitle())
            .build();
        row.set_sensitive(!refresher.is_busy(&item.key()));
        row.add_prefix(&gtk::Image::from_icon_name(item.icon()));
        row.add_suffix(&Self::kind_badge(item.kind()));

        if let Some((total, used)) = item.usage() {
            row.add_suffix(&Self::usage_bar(total, used));
        }

        let chosen = chosen_options(&item.key());
        row.add_suffix(&Self::permanent_check(&item, &refresher, &status, chosen.clone()));

        let state = item.state();
        if let State::Docked(dir) | State::System(dir) = &state {
            row.add_suffix(&Self::open_button(dir, status.clone()));
        }

        if let (Item::Share(share), State::Undocked) = (&item, &state) {
            for check in share_option_checks(&share.protocol, &chosen) {
                row.add_suffix(&check);
            }
        }

        match state {
            State::Docked(dir) => {
                let tooltip = format!("Undock (unmount) {}", item.noun());
                let button = Self::action_button("media-eject-symbolic", &tooltip);
                button.connect_clicked(move |button| {
                    let item = item.clone();
                    let dir = dir.clone();
                    let status = status.clone();
                    let busy = claim_row(button, &refresher, &item.key());
                    status.working(&format!("Undocking {}\u{2026}", item.title()));
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        let result = item.undock(&dir).await;
                        status.done();
                        status.report(result);
                    });
                });
                row.add_suffix(&button);
            }
            State::System(_) => {
                let lock_icon = gtk::Image::from_icon_name("changes-prevent-symbolic");
                lock_icon.set_tooltip_text(Some("System drive - cannot undock"));
                row.add_suffix(&lock_icon);
            }
            State::Undocked => {
                let tooltip = format!("Dock (mount) {}", item.noun());
                let button = Self::action_button("list-add-symbolic", &tooltip);
                button.connect_clicked(move |button| {
                    let parent = button.root().and_downcast::<gtk::Window>();
                    let busy = claim_row(button, &refresher, &item.key());
                    Self::dock_item(item.clone(), chosen.get(), parent, status.clone(), busy);
                });
                row.add_suffix(&button);
            }
        }

        row
    }

    /// Storage usage, shown on the rows of mounted drives.
    fn usage_bar(total: u64, used: u64) -> gtk::Box {
        let storage_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .valign(gtk::Align::Center)
            .build();

        let used_fraction = if total > 0 { used as f64 / total as f64 } else { 0.0 };
        let level_bar = gtk::LevelBar::builder()
            .min_value(0.0)
            .max_value(1.0)
            .value(used_fraction)
            .width_request(120)
            .build();
        level_bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_LOW, 0.75);
        level_bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_HIGH, 0.90);
        level_bar.add_offset_value(gtk::LEVEL_BAR_OFFSET_FULL, 1.0);

        let available = total.saturating_sub(used);
        let size_label = gtk::Label::builder()
            .label(format!(
                "{} available of {}",
                system::MountedDrive::format_size(available),
                system::MountedDrive::format_size(total)
            ))
            .css_classes(vec!["caption".to_string(), "dim-label".to_string()])
            .xalign(0.0)
            .build();

        storage_box.append(&level_bar);
        storage_box.append(&size_label);
        storage_box
    }

    /// The "permanently dock" box. The state is set before the handler is connected,
    /// so showing it runs nothing.
    fn permanent_check(
        item: &Item,
        refresher: &Refresher,
        status: &StatusHandle,
        chosen: Rc<Cell<network::ShareOptions>>,
    ) -> gtk::CheckButton {
        let check = gtk::CheckButton::builder()
            .tooltip_text("Permanently dock (mount automatically at boot)")
            .valign(gtk::Align::Center)
            .active(item.is_permanent())
            .build();
        check.set_sensitive(item.can_toggle_permanent());

        let item = item.clone();
        let refresher = refresher.clone();
        let status = status.clone();
        connect_permanent_toggle(&check, move |check, revert| {
            let enable = check.is_active();
            let options = chosen.get();
            let parent = check.root().and_downcast::<gtk::Window>();
            let item = item.clone();
            let status = status.clone();
            let busy = claim_row(check, &refresher, &item.key());
            status.working(&format!(
                "{} permanent dock for {}\u{2026}",
                if enable { "Setting up" } else { "Removing" },
                item.title()
            ));
            glib::spawn_future_local(async move {
                let _busy = busy;
                let outcome = item.set_permanent(enable, parent.as_ref(), options).await;
                status.done();
                if outcome.is_none() {
                    status.set_ok("Cancelled");
                }
                if !matches!(outcome, Some(Ok(_))) {
                    revert();
                }
                if let Some(result) = outcome {
                    status.report_dock(result);
                }
            });
        });

        check
    }

    /// A flat icon button for a row action.
    fn action_button(icon: &str, tooltip: &str) -> gtk::Button {
        let button = gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tooltip)
            .valign(gtk::Align::Center)
            .build();
        // Added, not set in the builder, which would drop GTK's "image-button".
        button.add_css_class("flat");
        button
    }

    /// List a share typed by the user in `typed`, and dock it if it is not docked.
    fn connect_share(
        share: network::NetworkShare,
        options: network::ShareOptions,
        typed: &RefCell<Vec<network::NetworkShare>>,
        refresher: &Refresher,
        parent: Option<gtk::Window>,
        status: &StatusHandle,
    ) {
        let check = match network::connect_check(&share) {
            Ok(check) => check,
            Err(e) => {
                tracing::error!("Failed to connect to {}: {e:#}", share.uri);
                status.set_error(&format!("Failed to connect to share: {e:#}"));
                return;
            }
        };

        typed.borrow_mut().push(share.clone());
        let key = share.busy_key();
        if let network::Connect::DockedAt(dir) = check {
            status.set_ok(&format!("{} is already docked at {}", share.uri, dir.display()));
        } else if !refresher.is_busy(&key) {
            let busy = refresher.busy(&key);
            Self::dock_item(Item::Share(share), options, parent, status.clone(), busy);
        }
        // Lists the new row.
        refresher.now();
    }

    /// Dock `item`. `busy` is held until this ends.
    fn dock_item(
        item: Item,
        options: network::ShareOptions,
        parent: Option<gtk::Window>,
        status: StatusHandle,
        busy: Busy,
    ) {
        status.working(&format!("Docking {}\u{2026}", item.title()));
        glib::spawn_future_local(async move {
            let _busy = busy;
            let outcome = item.dock(parent.as_ref(), options).await;
            status.done();
            match outcome {
                Some(result) => status.report(result),
                None => status.set_ok("Cancelled"),
            }
        });
    }

    /// Present the window to the user
    pub fn present(&self) {
        self.window.present();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::item::fixtures::{drive, share};

    #[test]
    fn test_chosen_options_survive_a_row_rebuild() {
        chosen_options("share:a").set(network::ShareOptions { read_only: true, as_me: false });
        assert!(chosen_options("share:a").get().read_only);
        assert!(!chosen_options("share:b").get().read_only);
    }

    #[test]
    fn test_revert_does_not_run_the_opposite_operation() {
        crate::ui::gtk_test(|| {
            let check = gtk::CheckButton::new();
            let requested = Rc::new(RefCell::new(Vec::new()));
            let requested_in_handler = requested.clone();
            connect_permanent_toggle(&check, move |check, revert| {
                requested_in_handler.borrow_mut().push(check.is_active());
                revert(); // the operation failed
            });

            check.set_active(true);
            check.set_active(true);

            assert!(!check.is_active());
            assert_eq!(*requested.borrow(), [true, true]);
        });
    }

    fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut all = vec![widget.clone()];
        for child in std::iter::successors(widget.first_child(), |child| child.next_sibling()) {
            all.extend(descendants(&child));
        }
        all
    }

    /// What a row offers: its action tooltips, and the "permanently dock" box's
    /// (ticked, enabled).
    fn offered(row: &adw::ActionRow) -> (Vec<String>, (bool, bool)) {
        let widgets = descendants(row.upcast_ref());
        let check = widgets
            .iter()
            .find_map(|widget| widget.downcast_ref::<gtk::CheckButton>())
            .expect("a permanently dock box");
        for button in widgets.iter().filter(|widget| widget.is::<gtk::Button>()) {
            let tooltip = button.tooltip_text().unwrap_or_default();
            if tooltip.starts_with("Dock") || tooltip.starts_with("Undock") {
                // GTK's own class for icon buttons, which sizes them.
                assert!(button.has_css_class("image-button"), "{tooltip}");
            }
        }
        let tooltips = widgets
            .iter()
            .filter_map(|widget| widget.tooltip_text())
            .map(|text| text.to_string())
            .collect();
        (tooltips, (check.is_active(), check.is_sensitive()))
    }

    #[test]
    fn test_status_shows_a_spinner_only_while_working() {
        crate::ui::gtk_test(|| {
            let status = StatusHandle::new();
            assert!(!status.spinner.is_visible());
            status.working("Docking x\u{2026}");
            assert!(status.spinner.is_visible() && status.spinner.is_spinning());
            assert!(!status.icon.is_visible());
            assert_eq!(status.label.label(), "Docking x\u{2026}");
            status.working("second");
            status.done();
            status.set_error("bad");
            assert!(status.spinner.is_visible(), "one operation still runs");
            status.done();
            status.set_error("bad");
            assert!(!status.spinner.is_visible() && !status.spinner.is_spinning());
            assert!(status.icon.is_visible());
        });
    }

    #[test]
    fn test_copy_button_shows_only_for_a_snippet() {
        crate::ui::gtk_test(|| {
            let status = StatusHandle::new();
            let done = |snippet: Option<&str>| {
                Ok(DockResult { message: "msg".into(), snippet: snippet.map(String::from) })
            };
            assert!(!status.copy.is_visible());
            status.report_dock(done(Some("fileSystems = {};")));
            assert!(status.copy.is_visible());
            assert_eq!(status.snippet.borrow().as_deref(), Some("fileSystems = {};"));
            status.report_dock(done(None));
            assert!(!status.copy.is_visible());
            status.report_dock(done(Some("x")));
            status.set_error("bad");
            assert!(!status.copy.is_visible());
        });
    }

    #[test]
    fn test_rows_offer_the_actions_their_state_allows() {
        const BOX: &str = "Permanently dock (mount automatically at boot)";
        const OPEN: &str = "Open in Files";
        crate::ui::gtk_test(|| {
            adw::init().unwrap();
            let refresher = Refresher::new(REFRESH_DELAY, |_| async {});
            let status = StatusHandle::new();
            let row = |item| offered(&Window::create_row(item, refresher.clone(), status.clone()));
            let tooltips = |all: &[&str]| all.iter().map(|s| s.to_string()).collect::<Vec<_>>();

            assert_eq!(
                row(drive(None, false)),
                (tooltips(&[BOX, "Dock (mount) drive"]), (false, false))
            );
            assert_eq!(
                row(drive(Some("/mnt/data"), true)),
                (tooltips(&[BOX, OPEN, "Undock (unmount) drive"]), (false, true))
            );
            assert_eq!(
                row(drive(Some("/"), false)),
                (tooltips(&[BOX, OPEN, "System drive - cannot undock"]), (false, false))
            );
            assert_eq!(
                row(share(None, true)),
                (
                    tooltips(&[
                        BOX,
                        "Mount read-only",
                        "Make the files belong to you (SMB only)",
                        "Dock (mount) share"
                    ]),
                    (true, true)
                )
            );
            assert_eq!(
                row(share(Some("/mnt/media"), false)),
                (tooltips(&[BOX, OPEN, "Undock (unmount) share"]), (false, true))
            );
        });
    }
}

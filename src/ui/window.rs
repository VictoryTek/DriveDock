use gtk::prelude::*;
use gtk::glib;
use libadwaita as adw;
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use crate::dock;
use crate::network;
use crate::system;
use crate::udisks::Udisks;
use crate::ui::connect::address_dialog;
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
    label: gtk::Label,
}

impl StatusHandle {
    fn set_ok(&self, message: &str) {
        self.icon.set_icon_name(Some("emblem-ok-symbolic"));
        self.label.set_label(message);
    }

    fn set_error(&self, message: &str) {
        self.icon.set_icon_name(Some("dialog-error-symbolic"));
        self.label.set_label(message);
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
            let (dialog, _) = address_dialog(move |share| {
                Self::connect_share(share, &typed, &refresher, dock_parent.clone(), &status);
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

        let icon = gtk::Image::from_icon_name("emblem-ok-symbolic");
        icon.set_valign(gtk::Align::Start);

        let label = gtk::Label::builder()
            .label("Ready \u{2014} DriveDock is ready to manage your drives and shares")
            .wrap(true)
            .xalign(0.0)
            .selectable(true)
            .hexpand(true)
            .build();

        status_box.append(&icon);
        status_box.append(&label);
        group.add(&status_box);

        (group.upcast(), StatusHandle { icon, label })
    }

    /// Repopulate the local drive rows. Call it through its `Refresher`.
    async fn refresh_local(rows: &DriveRows, status: &StatusHandle, refresher: &Refresher) {
        let mut local: Vec<gtk::Widget> = Vec::new();
        match system::list_local_drives().await {
            Ok(drives) => {
                for drive in drives {
                    let row = Self::create_local_drive_row(&drive, refresher.clone(), status.clone());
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
            Ok(shares) => {
                for share in shares {
                    let row = Self::create_network_share_row(&share, refresher.clone(), status.clone());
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

    /// Create a row for a local drive/partition.
    fn create_local_drive_row(
        drive: &system::MountedDrive,
        refresher: Refresher,
        status: StatusHandle,
    ) -> adw::ActionRow {
        let subtitle = if let Some(mount_point) = &drive.mount_point {
            format!("{} \u{2022} {} \u{2022} {}", drive.device, mount_point.display(), drive.fs_type)
        } else {
            format!("{} \u{2022} Not mounted", drive.device)
        };

        let row = adw::ActionRow::builder()
            .title(&drive.name)
            .subtitle(&subtitle)
            .build();

        row.set_sensitive(!refresher.is_busy(&drive.device));

        let icon = gtk::Image::from_icon_name(Self::icon_for_drive(drive));
        row.add_prefix(&icon);
        row.add_suffix(&Self::kind_badge("Local"));

        // Storage usage visualization, when mounted and stats are available.
        if let (Some(total), Some(used)) = (drive.total_size, drive.used_space) {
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
            row.add_suffix(&storage_box);
        }

        // "Permanently dock" toggle - only actionable once mounted (a mount point
        // and filesystem type are required to write the fstab entry), and never for
        // a drive with a system mount, whose fstab entry must not be removed. The state is set
        // before the handler is connected, so showing it runs nothing.
        let permanent_check = gtk::CheckButton::builder()
            .tooltip_text("Permanently dock (mount automatically at boot)")
            .valign(gtk::Align::Center)
            .active(!drive.fstab_dirs.is_empty())
            .build();
        permanent_check.set_sensitive(drive.can_toggle_permanent());

        {
            let device = drive.device.clone();
            let uuid = drive.uuid.clone();
            let mount_point = drive.mount_point.clone();
            let fs_type = drive.fs_type.clone();
            let status = status.clone();
            let refresher = refresher.clone();

            connect_permanent_toggle(&permanent_check, move |check, revert| {
                let Some(mount_point) = mount_point.clone() else {
                    return;
                };
                let enable = check.is_active();
                let device = device.clone();
                let uuid = uuid.clone();
                let fs_type = fs_type.clone();
                let status = status.clone();
                let refresher = refresher.clone();

                let busy = claim_row(check, &refresher, &device);
                glib::spawn_future_local(async move {
                    let _busy = busy;
                    let result = async {
                        let udisks = Udisks::new().await?;
                        let object = udisks
                            .find_block_object(&device, uuid.as_deref())
                            .await?;
                        dock::set_permanent_dock(
                            &udisks,
                            &object,
                            &mount_point.display().to_string(),
                            &fs_type,
                            "defaults",
                            enable,
                        )
                        .await
                    }
                    .await;

                    match result {
                        Ok(dock_result) => status.set_ok(&dock_result.message),
                        Err(e) => {
                            tracing::error!("Failed to toggle permanent dock: {e}");
                            status.set_error(&format!("Failed to update permanent dock: {e}"));
                            revert();
                        }
                    }
                });
            });
        }
        row.add_suffix(&permanent_check);

        if let Some(mount_point) = &drive.mount_point {
            row.add_suffix(&Self::open_button(mount_point, status.clone()));
        }

        // Dock/Undock button.
        if drive.is_mounted {
            if drive.is_safe_to_unmount {
                let undock_btn = gtk::Button::builder()
                    .icon_name("media-eject-symbolic")
                    .tooltip_text("Undock (unmount) drive")
                    .valign(gtk::Align::Center)
                    .build();
                undock_btn.add_css_class("flat");

                let device = drive.device.clone();
                let uuid = drive.uuid.clone();
                let mount_point = drive.mount_point.clone().unwrap();
                let status = status.clone();
                let refresher = refresher.clone();

                undock_btn.connect_clicked(move |btn| {
                    let device = device.clone();
                    let uuid = uuid.clone();
                    let mount_point = mount_point.clone();
                    let status = status.clone();
                    let refresher = refresher.clone();

                    let busy = claim_row(btn, &refresher, &device);
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match system::unmount_drive(&mount_point, &device, uuid.as_deref()).await {
                            Ok(()) => {
                                status.set_ok(&format!("Undocked {}", mount_point.display()));
                            }
                            Err(e) => {
                                tracing::error!("Failed to undock {}: {e}", mount_point.display());
                                status.set_error(&format!("Failed to undock drive: {e}"));
                            }
                        }
                    });
                });

                row.add_suffix(&undock_btn);
            } else {
                let lock_icon = gtk::Image::from_icon_name("changes-prevent-symbolic");
                lock_icon.set_tooltip_text(Some("System drive - cannot undock"));
                row.add_suffix(&lock_icon);
            }
        } else {
            let dock_btn = gtk::Button::builder()
                .icon_name("list-add-symbolic")
                .tooltip_text("Dock (mount) drive")
                .valign(gtk::Align::Center)
                .build();
            dock_btn.add_css_class("flat");

            let device = drive.device.clone();
            let uuid = drive.uuid.clone();
            let status = status.clone();
            let refresher = refresher.clone();

            dock_btn.connect_clicked(move |btn| {
                let device = device.clone();
                let uuid = uuid.clone();
                let status = status.clone();
                let refresher = refresher.clone();

                let busy = claim_row(btn, &refresher, &device);
                glib::spawn_future_local(async move {
                    let _busy = busy;
                    let result = async {
                        let udisks = Udisks::new().await?;
                        let object = udisks.find_block_object(&device, uuid.as_deref()).await?;
                        udisks.mount(&object).await
                    }
                    .await;

                    match result {
                        Ok(mount_path) => {
                            status.set_ok(&format!("Docked {device} at {mount_path}"));
                        }
                        Err(e) => {
                            tracing::error!("Failed to dock {device}: {e}");
                            status.set_error(&format!("Failed to dock drive: {e}"));
                        }
                    }
                });
            });

            row.add_suffix(&dock_btn);
        }

        row
    }

    /// Select appropriate icon for drive type
    fn icon_for_drive(drive: &system::MountedDrive) -> &'static str {
        if drive.device.contains("nvme") {
            "drive-harddisk-solidstate-symbolic"
        } else if drive.device.contains("mmcblk") {
            "media-flash-sd-symbolic"
        } else if drive.device.contains("loop") {
            "media-optical-symbolic"
        } else {
            "drive-harddisk-symbolic"
        }
    }

    /// Create a row for a network share.
    fn create_network_share_row(
        share: &network::NetworkShare,
        refresher: Refresher,
        status: StatusHandle,
    ) -> adw::ActionRow {
        let subtitle = share.uri.clone();

        let row = adw::ActionRow::builder()
            .title(&share.display_name)
            .subtitle(&subtitle)
            .build();

        row.set_sensitive(!refresher.is_busy(&share.busy_key()));

        let icon = gtk::Image::from_icon_name("folder-remote-symbolic");
        row.add_prefix(&icon);
        row.add_suffix(&Self::kind_badge(&share.protocol));

        // "Permanently dock" toggle - now a real `/etc/fstab` entry (via the
        // privileged helper), same guarantee as local drives, instead of the old
        // GVfs-era re-mount-on-login workaround.
        let permanent_check = gtk::CheckButton::builder()
            .tooltip_text("Permanently dock (mount automatically at boot)")
            .valign(gtk::Align::Center)
            .active(share.persisted)
            .build();

        {
            let share = share.clone();
            let status = status.clone();
            let refresher = refresher.clone();

            connect_permanent_toggle(&permanent_check, move |check, revert| {
                let enable = check.is_active();
                let share = share.clone();
                let status = status.clone();
                let refresher = refresher.clone();
                let parent_window = check.root().and_downcast_ref::<gtk::Window>().cloned();

                let busy = claim_row(check, &refresher, &share.busy_key());
                glib::spawn_future_local(async move {
                    let _busy = busy;
                    let needed = enable && share.protocol == "SMB";
                    let ask = network::collect_credentials(parent_window.as_ref());
                    let Ok(creds) = network::credentials_for(needed, ask).await else {
                        revert();
                        return;
                    };

                    let result = network::set_persistent(&share, creds, enable).await;
                    match result {
                        Ok(dock_result) => status.set_ok(&dock_result.message),
                        Err(e) => {
                            tracing::error!("Failed to toggle permanent dock: {e}");
                            status.set_error(&format!("Failed to update permanent dock: {e}"));
                            revert();
                        }
                    }
                });
            });
        }
        row.add_suffix(&permanent_check);

        if let Some(mount_point) = &share.mount_point {
            row.add_suffix(&Self::open_button(mount_point, status.clone()));
        }

        // Dock/Undock button.
        if share.mount_point.is_some() {
            let undock_btn = gtk::Button::builder()
                .icon_name("media-eject-symbolic")
                .tooltip_text("Undock (unmount) share")
                .valign(gtk::Align::Center)
                .build();
            undock_btn.add_css_class("flat");

            let share = share.clone();
            let status = status.clone();
            let refresher = refresher.clone();

            undock_btn.connect_clicked(move |btn| {
                let share = share.clone();
                let status = status.clone();
                let refresher = refresher.clone();

                let busy = claim_row(btn, &refresher, &share.busy_key());
                glib::spawn_future_local(async move {
                    let _busy = busy;
                    match network::unmount_share(&share).await {
                        Ok(()) => {
                            status.set_ok(&format!("Undocked {}", share.uri));
                        }
                        Err(e) => {
                            tracing::error!("Failed to undock {}: {e}", share.uri);
                            status.set_error(&format!("Failed to undock share: {e}"));
                        }
                    }
                });
            });

            row.add_suffix(&undock_btn);
        } else {
            let dock_btn = gtk::Button::builder()
                .icon_name("list-add-symbolic")
                .tooltip_text("Dock (mount) share")
                .valign(gtk::Align::Center)
                .build();
            dock_btn.add_css_class("flat");

            let share = share.clone();
            let status = status.clone();
            let refresher = refresher.clone();

            dock_btn.connect_clicked(move |btn| {
                let share = share.clone();
                let status = status.clone();
                let refresher = refresher.clone();
                let parent_window = btn
                    .root()
                    .and_downcast_ref::<gtk::Window>()
                    .cloned();

                let busy = claim_row(btn, &refresher, &share.busy_key());
                Self::dock_share(share, parent_window, status, busy);
            });

            row.add_suffix(&dock_btn);
        }

        row
    }

    /// List a share typed by the user in `typed`, and dock it if it is not docked.
    fn connect_share(
        mut share: network::NetworkShare,
        typed: &RefCell<Vec<network::NetworkShare>>,
        refresher: &Refresher,
        parent: Option<gtk::Window>,
        status: &StatusHandle,
    ) {
        let check = match network::connect_check(&mut share) {
            Ok(check) => check,
            Err(e) => {
                tracing::error!("Failed to connect to {}: {e:#}", share.uri);
                status.set_error(&format!("Failed to connect to share: {e:#}"));
                return;
            }
        };
        if let network::Connect::NameTaken(other) = check {
            status.set_error(&format!(
                "Cannot connect to {}: {other} already uses the name \"{}\"",
                share.uri, share.display_name
            ));
            return;
        }

        typed.borrow_mut().push(share.clone());
        let key = share.busy_key();
        if let network::Connect::DockedAt(dir) = check {
            status.set_ok(&format!("{} is already docked at {}", share.uri, dir.display()));
        } else if !refresher.is_busy(&key) {
            let busy = refresher.busy(&key);
            Self::dock_share(share, parent, status.clone(), busy);
        }
        // Lists the new row.
        refresher.now();
    }

    /// Mount `share`, asking for credentials first if it is SMB; cancelling that
    /// mounts nothing. `busy` is held until this ends.
    fn dock_share(
        share: network::NetworkShare,
        parent: Option<gtk::Window>,
        status: StatusHandle,
        busy: Busy,
    ) {
        glib::spawn_future_local(async move {
            let _busy = busy;
            let needed = share.protocol == "SMB";
            let ask = network::collect_credentials(parent.as_ref());
            let Ok(creds) = network::credentials_for(needed, ask).await else {
                return;
            };

            match network::mount_share(&share, creds).await {
                Ok(()) => {
                    status.set_ok(&format!("Docked {}", share.uri));
                }
                Err(e) => {
                    tracing::error!("Failed to dock {}: {e}", share.uri);
                    status.set_error(&format!("Failed to dock share: {e}"));
                }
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
        let tooltips = widgets
            .iter()
            .filter_map(|widget| widget.tooltip_text())
            .map(|text| text.to_string())
            .collect();
        (tooltips, (check.is_active(), check.is_sensitive()))
    }

    #[test]
    fn test_rows_offer_the_actions_their_state_allows() {
        const BOX: &str = "Permanently dock (mount automatically at boot)";
        const OPEN: &str = "Open in Files";
        crate::ui::gtk_test(|| {
            adw::init().unwrap();
            let refresher = Refresher::new(REFRESH_DELAY, |_| async {});
            let status = StatusHandle {
                icon: gtk::Image::new(),
                label: gtk::Label::new(None),
            };
            let drive = |mount_point: Option<&str>, safe| system::MountedDrive {
                device: "/dev/sda1".to_string(),
                name: "data".to_string(),
                uuid: None,
                mount_point: mount_point.map(Into::into),
                fs_type: "ext4".to_string(),
                total_size: None,
                used_space: None,
                is_mounted: mount_point.is_some(),
                is_safe_to_unmount: safe,
                fstab_dirs: Vec::new(),
            };
            let share = |mount_point: Option<&str>, persisted| network::NetworkShare {
                display_name: "media".to_string(),
                uri: "smb://fileserver/media".to_string(),
                protocol: "SMB".to_string(),
                mount_point: mount_point.map(Into::into),
                persisted,
            };
            let drive_row = |drive| {
                offered(&Window::create_local_drive_row(&drive, refresher.clone(), status.clone()))
            };
            let share_row = |share| {
                offered(&Window::create_network_share_row(&share, refresher.clone(), status.clone()))
            };
            let tooltips = |all: &[&str]| all.iter().map(|s| s.to_string()).collect::<Vec<_>>();

            assert_eq!(
                drive_row(drive(None, false)),
                (tooltips(&[BOX, "Dock (mount) drive"]), (false, false))
            );
            assert_eq!(
                drive_row(drive(Some("/mnt/data"), true)),
                (tooltips(&[BOX, OPEN, "Undock (unmount) drive"]), (false, true))
            );
            assert_eq!(
                drive_row(drive(Some("/"), false)),
                (tooltips(&[BOX, OPEN, "System drive - cannot undock"]), (false, false))
            );
            assert_eq!(
                share_row(share(None, true)),
                (tooltips(&[BOX, "Dock (mount) share"]), (true, true))
            );
            assert_eq!(
                share_row(share(Some("/mnt/media"), false)),
                (tooltips(&[BOX, OPEN, "Undock (unmount) share"]), (false, true))
            );
        });
    }
}

mod dock;
mod mount_table;
mod network;
mod system;
mod udisks;
mod ui;

use gtk::prelude::*;
use libadwaita as adw;

const APP_ID: &str = "io.github.victorytek.DriveDock";

fn main() -> glib::ExitCode {
    // Initialize tracing for logging
    tracing_subscriber::fmt::init();

    tracing::info!("Starting DriveDock application");

    // Create a new libadwaita application
    // Using libadwaita::Application ensures proper integration with GNOME
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .build();

    // X11 window icon; Wayland shells take it from the desktop file instead.
    // Must wait for `startup`, which is when GTK is initialised.
    app.connect_startup(|_| gtk::Window::set_default_icon_name(APP_ID));

    // Connect to the activate signal which is emitted when the application is launched
    app.connect_activate(build_ui);

    // Run the application
    app.run()
}

/// Build the main application UI
/// This function is called when the application is activated
fn build_ui(app: &adw::Application) {
    // Create the main application window using our custom window module
    let window = ui::window::Window::new(app);

    // Present the window to the user
    window.present();

    tracing::info!("DriveDock window presented");
}

#[cfg(test)]
mod tests {
    use super::APP_ID;

    #[test]
    fn desktop_entry_matches_app_id() {
        // The file name must be the application ID for the shell to match windows to it.
        let entry = include_str!("../data/io.github.victorytek.DriveDock.desktop");
        assert_eq!(APP_ID, "io.github.victorytek.DriveDock");
        assert!(gio::Application::id_is_valid(APP_ID));
        for line in [
            "Type=Application",
            "Exec=drivedock",
            "Icon=io.github.victorytek.DriveDock",
        ] {
            assert!(entry.lines().any(|l| l == line), "missing {line}");
        }
    }

    #[test]
    fn polkit_action_is_in_the_app_id_namespace() {
        let policy = include_str!("../data/polkit/io.github.victorytek.DriveDock.policy.in");
        let action = format!(r#"<action id="{APP_ID}.mount-network-share">"#);
        assert!(policy.contains(&action), "missing {action}");
    }
}

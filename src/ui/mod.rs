mod connect;
mod item;
mod refresh;
pub mod window;

// Re-export commonly used UI components
// pub use window::Window;

/// Run a widget test on the one thread GTK may be used from.
#[cfg(test)]
fn gtk_test(test: impl FnOnce() + Send + std::panic::UnwindSafe + 'static) {
    // CI has no display; GTK widgets cannot be created there.
    if ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .all(|var| std::env::var_os(var).is_none())
    {
        eprintln!("skipped: no display");
        return;
    }
    gtk::test_synced(test);
}

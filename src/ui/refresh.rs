//! Keeping the Drives list up to date.

use libadwaita as adw;
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

/// The rows of the Drives group: local drives, then network shares. Each part is
/// scanned and replaced on its own, so a slow network scan does not hold back a
/// plugged-in drive.
///
/// libadwaita keeps rows inside internal widgets, so they cannot be found again by
/// walking the group's children.
pub struct DriveRows {
    group: adw::PreferencesGroup,
    /// Shown when both scans have ended with neither drives nor shares.
    placeholder: gtk::Widget,
    local: RefCell<Vec<gtk::Widget>>,
    network: RefCell<Vec<gtk::Widget>>,
    shown: RefCell<Vec<gtk::Widget>>,
    local_scanned: Cell<bool>,
    network_scanned: Cell<bool>,
}

impl DriveRows {
    pub fn new(group: adw::PreferencesGroup, placeholder: gtk::Widget) -> Self {
        Self {
            group,
            placeholder,
            local: Default::default(),
            network: Default::default(),
            shown: Default::default(),
            local_scanned: Cell::new(false),
            network_scanned: Cell::new(false),
        }
    }

    pub fn show_local(&self, rows: Vec<gtk::Widget>) {
        self.local.replace(rows);
        self.local_scanned.set(true);
        self.show();
    }

    pub fn show_network(&self, rows: Vec<gtk::Widget>) {
        self.network.replace(rows);
        self.network_scanned.set(true);
        self.show();
    }

    fn show(&self) {
        for row in self.shown.take() {
            self.group.remove(&row);
        }
        let mut rows = self.local.borrow().clone();
        rows.extend(self.network.borrow().iter().cloned());
        if rows.is_empty() && self.local_scanned.get() && self.network_scanned.get() {
            rows.push(self.placeholder.clone());
        }
        for row in &rows {
            self.group.add(row);
        }
        self.shown.replace(rows);
    }
}

/// Runs the refresh it was given on the GTK main loop, one at a time: two running
/// together would each add every row.
#[derive(Clone)]
pub struct Refresher(Rc<Inner>);

struct Inner {
    delay: Duration,
    refresh: Box<dyn Fn(Refresher) -> Pin<Box<dyn Future<Output = ()>>>>,
    /// Bumped by every request, so a delayed one can tell it has been superseded.
    latest: Cell<u64>,
    running: Cell<bool>,
    again: Cell<bool>,
    /// Drives and shares with an operation in progress.
    busy: RefCell<HashSet<String>>,
    /// Those whose operation has ended, still busy until a new refresh starts.
    finished: RefCell<HashSet<String>>,
}

impl Refresher {
    /// `refresh` is handed the `Refresher`, for the rows it builds to use.
    pub fn new<F: Future<Output = ()> + 'static>(
        delay: Duration,
        refresh: impl Fn(Refresher) -> F + 'static,
    ) -> Self {
        Self(Rc::new(Inner {
            delay,
            refresh: Box::new(move |refresher| Box::pin(refresh(refresher))),
            latest: Cell::new(0),
            running: Cell::new(false),
            again: Cell::new(false),
            busy: Default::default(),
            finished: Default::default(),
        }))
    }

    /// Refresh now, or once more after the refresh that is running.
    pub fn now(&self) {
        self.supersede();
        if self.0.running.replace(true) {
            self.0.again.set(true);
            return;
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            loop {
                // This run reads the state those operations left behind.
                for key in this.0.finished.take() {
                    this.0.busy.borrow_mut().remove(&key);
                }
                (this.0.refresh)(this.clone()).await;
                if !this.0.again.take() {
                    break;
                }
            }
            this.0.running.set(false);
        });
    }

    /// Refresh once no further call has arrived for the delay.
    pub fn soon(&self) {
        let request = self.supersede();
        let this = self.clone();
        glib::spawn_future_local(async move {
            glib::timeout_future(this.0.delay).await;
            if this.0.latest.get() == request {
                this.now();
            }
        });
    }

    /// Mark `key` (a device or share source) as being operated on. Dropping the returned
    /// guard refreshes, and the key stays busy until that refresh starts: a row built
    /// from state read earlier must not offer to start the operation again.
    pub fn busy(&self, key: &str) -> Busy {
        self.0.finished.borrow_mut().remove(key);
        self.0.busy.borrow_mut().insert(key.to_string());
        Busy {
            refresher: self.clone(),
            key: key.to_string(),
        }
    }

    pub fn is_busy(&self, key: &str) -> bool {
        self.0.busy.borrow().contains(key)
    }

    fn supersede(&self) -> u64 {
        let request = self.0.latest.get() + 1;
        self.0.latest.set(request);
        request
    }
}

/// An operation in progress, from `Refresher::busy`.
pub struct Busy {
    refresher: Refresher,
    key: String,
}

impl Drop for Busy {
    fn drop(&mut self) {
        let key = std::mem::take(&mut self.key);
        self.refresher.0.finished.borrow_mut().insert(key);
        self.refresher.now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_local_drives_show_without_waiting_for_the_network_scan() {
        crate::ui::gtk_test(|| {
            adw::init().unwrap();
            let row = || -> gtk::Widget { adw::ActionRow::new().upcast() };
            let (placeholder, share, old_drive, new_drive) = (row(), row(), row(), row());
            let list = DriveRows::new(adw::PreferencesGroup::new(), placeholder.clone());
            let shown = |row: &gtk::Widget| row.parent().is_some();

            list.show_local(vec![]);
            assert!(!shown(&placeholder), "nothing is known yet");
            list.show_network(vec![]);
            assert!(shown(&placeholder));

            list.show_local(vec![old_drive.clone()]);
            assert!(shown(&old_drive) && !shown(&placeholder));
            list.show_network(vec![share.clone()]);

            list.show_local(vec![new_drive.clone()]);
            assert!(shown(&new_drive) && !shown(&old_drive));
            assert!(shown(&share), "share rows stay until the next scan ends");
        });
    }

    /// Run `test` on a main loop of its own, with a way to let that loop run.
    fn on_main_loop(test: impl FnOnce(&dyn Fn(u64))) {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                test(&|ms| context.block_on(glib::timeout_future(Duration::from_millis(ms))))
            })
            .unwrap();
    }

    #[test]
    fn test_a_burst_of_changes_refreshes_once_after_it_ends() {
        on_main_loop(|wait| {
            let runs = Rc::new(Cell::new(0));
            let counted = runs.clone();
            let refresher = Refresher::new(Duration::from_millis(200), move |_| {
                counted.set(counted.get() + 1);
                async {}
            });

            for _ in 0..3 {
                refresher.soon();
                wait(100);
            }
            assert_eq!(runs.get(), 0, "ran during the burst");

            wait(400);
            assert_eq!(runs.get(), 1);
        });
    }

    #[test]
    fn test_requests_during_a_refresh_run_one_more_after_it() {
        on_main_loop(|wait| {
            // (started, running now, most running at once)
            let runs = Rc::new(Cell::new((0, 0, 0)));
            let counted = runs.clone();
            let refresher = Refresher::new(Duration::from_millis(10), move |_| {
                let runs = counted.clone();
                let (started, running, most) = runs.get();
                runs.set((started + 1, running + 1, most.max(running + 1)));
                async move {
                    glib::timeout_future(Duration::from_millis(100)).await;
                    let (started, running, most) = runs.get();
                    runs.set((started, running - 1, most));
                }
            });

            refresher.now();
            wait(20);
            refresher.now();
            refresher.soon();
            wait(500);

            assert_eq!(runs.get(), (2, 0, 1));
        });
    }

    #[test]
    fn test_a_drive_stays_busy_until_a_refresh_started_after_its_operation() {
        on_main_loop(|wait| {
            // What each refresh saw of the drive when it was ready to show its rows.
            let seen = Rc::new(RefCell::new(Vec::new()));
            let recorded = seen.clone();
            let refresher = Refresher::new(Duration::from_millis(10), move |refresher| {
                let seen = recorded.clone();
                async move {
                    glib::timeout_future(Duration::from_millis(100)).await;
                    seen.borrow_mut().push(refresher.is_busy("/dev/sda1"));
                }
            });

            let operation = refresher.busy("/dev/sda1");
            assert!(!refresher.is_busy("/dev/sdb1"));
            refresher.now();
            wait(20);
            // The operation ends while that refresh still holds what it read before.
            drop(operation);
            wait(500);

            assert_eq!(*seen.borrow(), [true, false]);
        });
    }
}

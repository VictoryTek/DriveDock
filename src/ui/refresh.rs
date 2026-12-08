//! Keeping the Drives list up to date.

use libadwaita as adw;
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

/// The rows shown in a preferences group. libadwaita keeps rows inside internal
/// widgets, so they cannot be found again by walking the group's children.
#[derive(Clone)]
pub struct RowList {
    group: adw::PreferencesGroup,
    rows: Rc<RefCell<Vec<gtk::Widget>>>,
}

impl RowList {
    pub fn new(group: adw::PreferencesGroup) -> Self {
        Self { group, rows: Default::default() }
    }

    /// Remove the rows shown now and show `rows` instead.
    pub fn replace(&self, rows: Vec<gtk::Widget>) {
        for row in self.rows.take() {
            self.group.remove(&row);
        }
        for row in &rows {
            self.group.add(row);
        }
        self.rows.replace(rows);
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

    fn supersede(&self) -> u64 {
        let request = self.0.latest.get() + 1;
        self.0.latest.set(request);
        request
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_replace_removes_the_old_rows() {
        crate::ui::gtk_test(|| {
            adw::init().unwrap();
            let list = RowList::new(adw::PreferencesGroup::new());
            let old: gtk::Widget = adw::ActionRow::new().upcast();
            let new: gtk::Widget = adw::ActionRow::new().upcast();

            list.replace(vec![old.clone()]);
            list.replace(vec![new.clone()]);

            assert!(old.parent().is_none());
            assert!(new.parent().is_some());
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
            // (started, running at once, most running at once)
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
}

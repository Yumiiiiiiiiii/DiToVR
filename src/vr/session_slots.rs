//! Ownership boundary for a single session and its independently created overlays.
//! Fields are ordered so both overlay handles are dropped before their backend/session.

use std::time::{Duration, Instant};

pub(super) trait OverlayBackend {
    type Notification;
    type Dashboard;
    type Error;

    fn create_notification(&self) -> Result<Self::Notification, Self::Error>;
    fn create_dashboard(&self) -> Result<Self::Dashboard, Self::Error>;
    fn identify_registered_application(&self) {}
    fn quit_requested(&self) -> bool;
    fn steamvr_process_running(&self) -> Option<bool>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SlotState {
    NotCreated,
    Ready,
    Failed,
}

pub(super) struct Slot<T> {
    pub(super) value: Option<T>,
    pub(super) state: SlotState,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self {
            value: None,
            state: SlotState::NotCreated,
        }
    }
}

impl<T> Slot<T> {
    pub(super) fn clear(&mut self) {
        self.value = None;
        self.state = SlotState::NotCreated;
    }
    pub(super) fn create<E>(&mut self, create: impl FnOnce() -> Result<T, E>) -> Result<(), E> {
        if self.value.is_some() {
            return Ok(());
        }
        match create() {
            Ok(value) => {
                self.value = Some(value);
                self.state = SlotState::Ready;
                Ok(())
            }
            Err(error) => {
                self.state = SlotState::Failed;
                Err(error)
            }
        }
    }
}

impl<B: OverlayBackend> Drop for OverlaySlots<B> {
    fn drop(&mut self) {
        self.dashboard.clear();
        self.notification.clear();
    }
}

pub(super) struct OverlaySlots<B: OverlayBackend> {
    pub(super) dashboard: Slot<B::Dashboard>,
    pub(super) notification: Slot<B::Notification>,
    pub(super) backend: B,
    last_process_check: Instant,
}

impl<B: OverlayBackend> OverlaySlots<B> {
    #[cfg(test)]
    pub(super) fn new(backend: B) -> Self {
        Self::new_at(backend, Instant::now())
    }

    pub(super) fn new_at(backend: B, now: Instant) -> Self {
        Self {
            dashboard: Slot::default(),
            notification: Slot::default(),
            backend,
            last_process_check: now,
        }
    }

    pub(super) fn create_notification(&mut self) -> Result<(), B::Error> {
        self.notification
            .create(|| self.backend.create_notification())
    }

    pub(super) fn create_dashboard(&mut self) -> Result<(), B::Error> {
        self.dashboard.create(|| self.backend.create_dashboard())
    }

    pub(super) fn session_disconnected_at(
        &mut self,
        now: Instant,
        process_check_interval: Duration,
    ) -> bool {
        if self.backend.quit_requested() {
            return true;
        }
        if now.saturating_duration_since(self.last_process_check) >= process_check_interval {
            self.last_process_check = now;
            if self.backend.steamvr_process_running() == Some(false) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
pub(super) mod fake {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    pub(in crate::vr) struct Fake {
        pub(in crate::vr) next: Cell<u32>,
        pub(in crate::vr) fail_dashboard: Cell<bool>,
        pub(in crate::vr) fail_notification: Cell<bool>,
        pub(in crate::vr) quit_requested: Cell<bool>,
        pub(in crate::vr) steamvr_running: Cell<Option<bool>>,
        pub(in crate::vr) quit_checks: Cell<usize>,
        pub(in crate::vr) process_checks: Cell<usize>,
        pub(in crate::vr) session: Rc<()>,
        pub(in crate::vr) drops: Rc<RefCell<Vec<u32>>>,
    }
    pub(in crate::vr) struct Handle {
        pub(in crate::vr) id: u32,
        pub(in crate::vr) session: Rc<()>,
        drops: Rc<RefCell<Vec<u32>>>,
    }
    impl Drop for Handle {
        fn drop(&mut self) {
            self.drops.borrow_mut().push(self.id);
        }
    }
    impl Drop for Fake {
        fn drop(&mut self) {
            self.drops.borrow_mut().push(0);
        }
    }
    impl OverlayBackend for Fake {
        type Notification = Handle;
        type Dashboard = Handle;
        type Error = &'static str;
        fn create_notification(&self) -> Result<Handle, Self::Error> {
            if self.fail_notification.get() {
                return Err("notification failed");
            }
            self.next.set(self.next.get() + 1);
            Ok(Handle {
                id: self.next.get(),
                session: self.session.clone(),
                drops: self.drops.clone(),
            })
        }
        fn create_dashboard(&self) -> Result<Handle, Self::Error> {
            if self.fail_dashboard.get() {
                return Err("dashboard failed");
            }
            self.next.set(self.next.get() + 1);
            Ok(Handle {
                id: self.next.get(),
                session: self.session.clone(),
                drops: self.drops.clone(),
            })
        }
        fn quit_requested(&self) -> bool {
            self.quit_checks.set(self.quit_checks.get() + 1);
            self.quit_requested.get()
        }
        fn steamvr_process_running(&self) -> Option<bool> {
            self.process_checks.set(self.process_checks.get() + 1);
            self.steamvr_running.get()
        }
    }

    #[test]
    fn independent_handles_share_one_session_and_keep_independent_failure_state() {
        let session = Rc::new(());
        let drops = Rc::new(RefCell::new(Vec::new()));
        let mut slots = OverlaySlots::new(Fake {
            next: Cell::new(0),
            fail_dashboard: Cell::new(true),
            fail_notification: Cell::new(false),
            quit_requested: Cell::new(false),
            steamvr_running: Cell::new(Some(true)),
            quit_checks: Cell::new(0),
            process_checks: Cell::new(0),
            session: session.clone(),
            drops: drops.clone(),
        });
        assert_eq!(slots.notification.state, SlotState::NotCreated);
        assert_eq!(slots.dashboard.state, SlotState::NotCreated);
        slots.create_notification().unwrap();
        assert_eq!(slots.dashboard.state, SlotState::NotCreated);
        assert_eq!(slots.create_dashboard(), Err("dashboard failed"));
        assert_eq!(slots.notification.state, SlotState::Ready);
        assert_eq!(slots.dashboard.state, SlotState::Failed);
        let notification = slots.notification.value.as_ref().unwrap();
        assert_eq!(notification.id, 1);
        assert!(Rc::ptr_eq(&notification.session, &session));
        slots.backend.fail_dashboard.set(false);
        slots.create_dashboard().unwrap();
        let dashboard = slots.dashboard.value.as_ref().unwrap();
        assert_eq!(dashboard.id, 2);
        assert!(Rc::ptr_eq(&dashboard.session, &session));
        slots.create_notification().unwrap();
        assert_eq!(slots.notification.value.as_ref().unwrap().id, 1);
        assert_eq!(slots.dashboard.state, SlotState::Ready);
        slots.notification.clear();
        assert_eq!(slots.notification.state, SlotState::NotCreated);
        assert_eq!(slots.dashboard.value.as_ref().unwrap().id, 2);
        slots.backend.fail_notification.set(true);
        assert_eq!(slots.create_notification(), Err("notification failed"));
        assert_eq!(slots.notification.state, SlotState::Failed);
        assert_eq!(slots.dashboard.value.as_ref().unwrap().id, 2);
        slots.backend.fail_notification.set(false);
        slots.create_notification().unwrap();
        assert_eq!(slots.notification.value.as_ref().unwrap().id, 3);
        assert_eq!(slots.dashboard.value.as_ref().unwrap().id, 2);
        drop(slots);
        assert_eq!(*drops.borrow(), [1, 2, 3, 0]);
    }

    #[test]
    fn session_disconnect_checks_quit_and_steamvr_process_without_notification_handle() {
        let start = Instant::now();
        let interval = Duration::from_secs(1);
        let session = Rc::new(());
        let drops = Rc::new(RefCell::new(Vec::new()));
        let mut slots = OverlaySlots::new_at(
            Fake {
                next: Cell::new(0),
                fail_dashboard: Cell::new(false),
                fail_notification: Cell::new(true),
                quit_requested: Cell::new(false),
                steamvr_running: Cell::new(Some(true)),
                quit_checks: Cell::new(0),
                process_checks: Cell::new(0),
                session,
                drops: drops.clone(),
            },
            start,
        );
        // Notification creation fails while dashboard succeeds; session health still works.
        slots.create_dashboard().unwrap();
        assert_eq!(slots.create_notification(), Err("notification failed"));
        assert!(slots.notification.value.is_none());

        // Before the interval elapses, only quit is polled; process enumeration is skipped.
        assert!(!slots.session_disconnected_at(start + Duration::from_millis(500), interval));
        assert_eq!(slots.backend.quit_checks.get(), 1);
        assert_eq!(slots.backend.process_checks.get(), 0);

        // At the interval, Some(true) keeps the session connected.
        assert!(!slots.session_disconnected_at(start + interval, interval));
        assert_eq!(slots.backend.quit_checks.get(), 2);
        assert_eq!(slots.backend.process_checks.get(), 1);

        // Unknown process status (None) does not disconnect.
        slots.backend.steamvr_running.set(None);
        assert!(!slots.session_disconnected_at(start + 2 * interval, interval));
        assert_eq!(slots.backend.process_checks.get(), 2);

        // SteamVR process gone (Some(false)) disconnects once the interval elapses.
        slots.backend.steamvr_running.set(Some(false));
        assert!(!slots
            .session_disconnected_at(start + 2 * interval + Duration::from_millis(500), interval));
        assert_eq!(slots.backend.process_checks.get(), 2);
        assert!(slots.session_disconnected_at(start + 3 * interval, interval));
        assert_eq!(slots.backend.process_checks.get(), 3);

        // VREvent_Quit disconnects immediately without waiting for the process check interval.
        slots.backend.steamvr_running.set(Some(true));
        slots.backend.quit_requested.set(true);
        assert!(slots
            .session_disconnected_at(start + 3 * interval + Duration::from_millis(50), interval));
        assert_eq!(slots.backend.process_checks.get(), 3);

        // Dropping the session releases the dashboard before the backend.
        drop(slots);
        assert_eq!(*drops.borrow(), [1, 0]);
    }
}

//! Timing and buffering for notifications shown one at a time.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const MAX_NOTIFICATIONS: usize = 8;
pub const DEFAULT_DISPLAY_TIME: Duration = Duration::from_secs(5);
pub const FADE_TIME: Duration = Duration::from_millis(200);

/// A notification and its current opacity.
pub struct VisibleNotification<'a, T> {
    pub notification: &'a T,
    pub alpha: f32,
}

pub(super) struct ActiveSample<'a, T> {
    pub id: u64,
    pub notification: &'a T,
    pub alpha: f32,
    pub next_frame_in: Duration,
}

struct ActiveNotification<T> {
    id: u64,
    item: T,
    started: Instant,
    duration: Duration,
}

/// A bounded FIFO. One slot is reserved for the current notification while it is visible.
/// Duplicate items are suppressed by equality while queued or on screen.
pub struct NotificationQueue<T, C = fn() -> Instant> {
    pending: VecDeque<T>,
    active: Option<ActiveNotification<T>>,
    next_id: Option<u64>,
    display_time: Duration,
    now: C,
}

impl<T> Default for NotificationQueue<T> {
    fn default() -> Self {
        Self::new(Instant::now, DEFAULT_DISPLAY_TIME)
    }
}

impl<T, C: Fn() -> Instant> NotificationQueue<T, C> {
    /// Display time includes both fades and is at least 400 ms.
    pub fn new(now: C, display_time: Duration) -> Self {
        Self {
            pending: VecDeque::with_capacity(MAX_NOTIFICATIONS),
            active: None,
            next_id: Some(0),
            display_time: display_time.max(2 * FADE_TIME),
            now,
        }
    }

    pub(super) fn now(&self) -> Instant {
        (self.now)()
    }

    /// Enqueue a notification, evicting the oldest waiting item when full.
    /// Returns false when the same notification is already queued or visible.
    pub fn push(&mut self, notification: T) -> bool
    where
        T: PartialEq,
    {
        self.push_with_eviction(notification, PartialEq::eq).is_ok()
    }

    pub(super) fn push_with_eviction(
        &mut self,
        notification: T,
        same: impl Fn(&T, &T) -> bool,
    ) -> Result<Option<T>, T> {
        self.expire((self.now)());
        if self
            .active
            .as_ref()
            .is_some_and(|active| same(&active.item, &notification))
            || self.pending.iter().any(|item| same(item, &notification))
        {
            return Err(notification);
        }
        let evicted =
            if self.pending.len() + usize::from(self.active.is_some()) == MAX_NOTIFICATIONS {
                self.pending.pop_front()
            } else {
                None
            };
        self.pending.push_back(notification);
        Ok(evicted)
    }

    pub(super) fn take_pending_if(&mut self, predicate: impl FnOnce(&T) -> bool) -> Option<T> {
        if self.pending.front().is_some_and(predicate) {
            self.pending.pop_front()
        } else {
            None
        }
    }

    pub(super) fn retain_pending(&mut self, keep: impl FnMut(&mut T) -> bool) {
        self.pending.retain_mut(keep);
    }

    pub(super) fn active_mut(&mut self, id: u64) -> Option<&mut T> {
        self.active
            .as_mut()
            .filter(|active| active.id == id)
            .map(|active| &mut active.item)
    }

    pub(super) fn clear_active(&mut self) -> Option<T> {
        self.active.take().map(|active| active.item)
    }

    pub(super) fn clear_active_if(&mut self, id: u64) -> Option<T> {
        if self.active.as_ref().is_some_and(|active| active.id == id) {
            self.clear_active()
        } else {
            None
        }
    }

    /// Sample the currently visible notification without promoting queued items.
    pub(super) fn sample_active(&mut self, step: Duration) -> Option<ActiveSample<'_, T>> {
        let now = (self.now)();
        self.expire(now);
        let active = self.active.as_ref()?;
        Some(active.sample(now, step))
    }

    /// Promote the next queued notification (when idle) and sample its opacity.
    pub(super) fn sample_next(
        &mut self,
        step: Duration,
        duration_of: impl FnOnce(&T) -> Duration,
    ) -> Option<ActiveSample<'_, T>> {
        let now = (self.now)();
        self.expire(now);
        if self.active.is_none() {
            let id = self.next_id?;
            let item = self.pending.pop_front()?;
            let duration = duration_of(&item).max(2 * FADE_TIME);
            self.next_id = id.checked_add(1);
            self.active = Some(ActiveNotification {
                id,
                item,
                started: now,
                duration,
            });
        }
        let active = self.active.as_ref()?;
        Some(active.sample(now, step))
    }

    /// Advance the display and return the current notification for this tick.
    /// An item starts its display interval when it is first selected here.
    pub fn sample(&mut self) -> Option<VisibleNotification<'_, T>> {
        let display_time = self.display_time;
        let sample = self.sample_next(FADE_TIME, |_| display_time)?;
        Some(VisibleNotification {
            notification: sample.notification,
            alpha: sample.alpha,
        })
    }

    fn expire(&mut self, now: Instant) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| now.saturating_duration_since(active.started) >= active.duration)
        {
            self.active = None;
        }
    }
}

impl<T> ActiveNotification<T> {
    fn sample(&self, now: Instant, step: Duration) -> ActiveSample<'_, T> {
        let elapsed = now.saturating_duration_since(self.started);
        ActiveSample {
            id: self.id,
            notification: &self.item,
            alpha: fade_alpha(elapsed, self.duration),
            next_frame_in: next_fade_delay(elapsed, self.duration, step),
        }
    }
}

fn fade_alpha(elapsed: Duration, duration: Duration) -> f32 {
    elapsed
        .min(duration.saturating_sub(elapsed))
        .min(FADE_TIME)
        .as_secs_f32()
        / FADE_TIME.as_secs_f32()
}

fn next_fade_delay(elapsed: Duration, duration: Duration, step: Duration) -> Duration {
    let remaining = duration.saturating_sub(elapsed);
    if elapsed < FADE_TIME {
        (FADE_TIME - elapsed).min(step)
    } else if remaining > FADE_TIME {
        remaining - FADE_TIME
    } else {
        remaining.min(step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn samples_fades_and_expires_after_five_seconds() {
        let start = Instant::now();
        let offset = Cell::new(Duration::ZERO);
        let mut queue = NotificationQueue::new(|| start + offset.get(), DEFAULT_DISPLAY_TIME);
        assert!(queue.sample().is_none());
        assert!(queue.push(17));
        for (millis, alpha) in [(0, 0.0), (100, 0.5), (200, 1.0), (4_800, 1.0), (4_900, 0.5)] {
            offset.set(Duration::from_millis(millis));
            let frame = queue.sample().unwrap();
            assert_eq!(*frame.notification, 17);
            assert_eq!(frame.alpha, alpha);
        }
        offset.set(DEFAULT_DISPLAY_TIME);
        assert!(queue.sample().is_none());
        assert!(queue.push(17));
    }

    #[test]
    fn drops_oldest_waiting_items_during_a_burst() {
        let start = Instant::now();
        let now = Cell::new(start);
        let mut queue = NotificationQueue::new(|| now.get(), DEFAULT_DISPLAY_TIME);
        assert!(queue.push(0));
        assert_eq!(*queue.sample().unwrap().notification, 0);
        assert!(!queue.push(0));
        for next in 1..10_000 {
            assert!(queue.push(next));
            assert!(queue.pending.len() < MAX_NOTIFICATIONS);
        }
        assert!(!queue.push(9_999));
        assert_eq!(*queue.sample().unwrap().notification, 0);
        for expected in (10_001 - MAX_NOTIFICATIONS)..10_000 {
            now.set(now.get() + DEFAULT_DISPLAY_TIME);
            assert_eq!(*queue.sample().unwrap().notification, expected);
        }
        now.set(now.get() + DEFAULT_DISPLAY_TIME);
        assert!(queue.sample().is_none());
    }

    #[test]
    fn queued_notifications_get_a_full_interval_after_a_late_tick() {
        let start = Instant::now();
        let now = Cell::new(start);
        let mut queue = NotificationQueue::new(|| now.get(), DEFAULT_DISPLAY_TIME);
        assert!(queue.push("first"));
        assert!(!queue.push("first"));
        assert!(queue.push("second"));
        assert_eq!(*queue.sample().unwrap().notification, "first");
        now.set(start + 3 * DEFAULT_DISPLAY_TIME);
        let next = queue.sample().unwrap();
        assert_eq!(*next.notification, "second");
        assert_eq!(next.alpha, 0.0);
    }

    #[test]
    fn does_not_wrap_or_reuse_notification_id_after_u64_max() {
        let start = Instant::now();
        let now = Cell::new(start);
        let mut queue = NotificationQueue::new(|| now.get(), DEFAULT_DISPLAY_TIME);
        queue.next_id = Some(u64::MAX);

        // Sampling an empty queue does not consume the final ID.
        assert!(queue
            .sample_next(FADE_TIME, |_| DEFAULT_DISPLAY_TIME)
            .is_none());
        assert_eq!(queue.next_id, Some(u64::MAX));

        assert!(queue.push("last"));
        let sample = queue
            .sample_next(FADE_TIME, |_| DEFAULT_DISPLAY_TIME)
            .unwrap();
        assert_eq!(sample.id, u64::MAX);
        assert_eq!(*sample.notification, "last");
        assert_eq!(queue.next_id, None);

        // Once u64::MAX has been issued, subsequent items are not promoted with a wrapped ID.
        now.set(start + DEFAULT_DISPLAY_TIME);
        assert!(queue.push("after-max"));
        assert!(queue
            .sample_next(FADE_TIME, |_| DEFAULT_DISPLAY_TIME)
            .is_none());
        assert_eq!(queue.pending.front(), Some(&"after-max"));
    }
}

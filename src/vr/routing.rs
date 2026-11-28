//! Selects one destination at enqueue time and owns the active backend's lifetime.

use super::{
    create_xsoverlay_channel,
    overlay_placement::overlay_placement,
    overlay_queue::{NotificationQueue, DEFAULT_DISPLAY_TIME},
    overlay_render, settings_page, xsoverlay_loop, DashboardEventSource, OpenVrDashboard,
    OpenVrOverlay, OverlayError, OverlayTransform, QueuedNotification, XsOverlaySender,
};
use super::{
    openvr::OpenVrSession,
    session_slots::{OverlayBackend, OverlaySlots, SlotState},
};
use crate::{
    config::{Config, OverlayAnchor, OverlayMode},
    diagnostics::Outcome,
};
use reqwest::Client;
use serde::Serialize;
use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch, Notify},
    task::JoinSet,
    time::{self, Instant},
};

const RETRY_DELAY: Duration = Duration::from_secs(10);
const DISPLAY_RETRY_DELAY: Duration = Duration::from_secs(60);
const CHECK_INTERVAL: Duration = Duration::from_secs(1);
// ~90 Hz active Dashboard polling (matches standard SteamVR HMD cadence; inactive polling stays on CHECK_INTERVAL).
const DASHBOARD_POLL_INTERVAL: Duration = Duration::from_millis(11);
const DASHBOARD_UPLOAD_RETRY: Duration = Duration::from_secs(1);
const DASHBOARD_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const FADE_FRAME: Duration = Duration::from_millis(25);
const AVATAR_REFRESH_WINDOW: Duration = Duration::from_millis(800);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
static NATIVE_WORKER: AtomicBool = AtomicBool::new(false);

struct NativeWorker;

impl Drop for NativeWorker {
    fn drop(&mut self) {
        NATIVE_WORKER.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayRoute {
    Native,
    Xsoverlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayReason {
    Stopped,
    DiagnosticOnly,
    Disabled,
    ExplicitXsoverlay,
    ProbingNative,
    NativeReady,
    SteamVrUnavailable,
    DllMissing,
    NativeInitializationFailed,
    NativeDisconnected,
    NativeDisplayFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct OverlayStatus {
    pub route: Option<OverlayRoute>,
    pub reason: OverlayReason,
    pub ready: bool,
}

impl OverlayStatus {
    pub fn inactive(reason: OverlayReason) -> Self {
        Self {
            route: None,
            reason,
            ready: false,
        }
    }
}

enum Destination {
    Native(Arc<NativeQueue>),
    Xsoverlay(mpsc::Sender<QueuedNotification>, Arc<AtomicBool>),
}

type SharedClock = Arc<dyn Fn() -> std::time::Instant + Send + Sync>;
type QueueClock = Box<dyn Fn() -> std::time::Instant + Send + Sync>;

fn tokio_clock() -> SharedClock {
    Arc::new(|| Instant::now().into_std())
}

pub(super) struct NativeQueue {
    state: Mutex<NotificationQueue<QueuedNotification, QueueClock>>,
    ready: Notify,
}

impl Default for NativeQueue {
    fn default() -> Self {
        Self::with_clock(tokio_clock())
    }
}

enum ActivePoll {
    Fade {
        alpha: f32,
        next_frame_in: Duration,
    },
    Refresh {
        card: NativeCard,
        next_frame_in: Duration,
    },
    Invalidated,
    Expired,
}

enum NextAction {
    Show {
        id: u64,
        card: NativeCard,
        alpha: f32,
        next_frame_in: Duration,
    },
    AudioOnly {
        note: QueuedNotification,
        no_overlay_on_failure: bool,
    },
    Empty,
}

impl NativeQueue {
    fn with_clock(clock: SharedClock) -> Self {
        let queue_clock: QueueClock = Box::new(move || clock());
        Self {
            state: Mutex::new(NotificationQueue::new(queue_clock, DEFAULT_DISPLAY_TIME)),
            ready: Notify::new(),
        }
    }

    pub(super) fn now(&self) -> std::time::Instant {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).now()
    }

    pub(super) fn enqueue(&self, note: QueuedNotification, on_queued: impl FnOnce()) -> bool {
        let mut queue = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = queue.now();
        queue.retain_pending(|waiting| {
            if waiting.expires.into_std() <= now {
                waiting.finish(Outcome::DropExpired);
                return false;
            }
            true
        });
        match queue.push_with_eviction(note, QueuedNotification::same_card) {
            Ok(evicted) => {
                if let Some(mut evicted) = evicted {
                    evicted.finish(Outcome::DropFull);
                }
                on_queued();
                self.ready.notify_one();
                true
            }
            Err(mut duplicate) => {
                duplicate.finish(Outcome::DropPolicy);
                false
            }
        }
    }

    fn poll_active(&self, id: u64, anchor_ready: bool) -> ActivePoll {
        let mut queue = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = queue.now();
        let Some(sample) = queue.sample_active(FADE_FRAME) else {
            return ActivePoll::Expired;
        };
        if sample.id != id {
            return ActivePoll::Expired;
        }
        if !anchor_ready
            || !sample.notification.allowed()
            || sample.notification.sound_only.load(Ordering::SeqCst)
        {
            queue.clear_active();
            return ActivePoll::Invalidated;
        }
        let alpha = sample.alpha;
        let deadline = sample.notification.avatar_deadline;
        let avatar_ready = deadline.is_some_and(|deadline| {
            sample.notification.avatar.as_ref().is_some_and(|entry| {
                matches!(
                    &*entry.borrow(),
                    super::avatar::Status::Ready(profile) if profile.completed <= deadline
                )
            })
        });
        let avatar_pending = sample
            .notification
            .avatar
            .as_ref()
            .is_some_and(|entry| matches!(*entry.borrow(), super::avatar::Status::Pending));
        let refresh = alpha >= 1.0
            && avatar_ready
            && !sample.notification.avatar_presented
            && !sample.notification.avatar_refresh_skipped;
        let card = refresh.then(|| NativeCard::from(sample.notification));
        let next_frame_in = if avatar_pending && deadline.is_some_and(|deadline| now < deadline) {
            sample.next_frame_in.min(Duration::from_millis(50))
        } else {
            sample.next_frame_in
        };
        if let Some(card) = card {
            return ActivePoll::Refresh {
                card,
                next_frame_in,
            };
        }
        ActivePoll::Fade {
            alpha,
            next_frame_in,
        }
    }

    fn invalidate_active(&self, id: u64, anchor_ready: bool) -> bool {
        let mut queue = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(note) = queue.active_mut(id) else {
            return false;
        };
        if !anchor_ready || !note.allowed() || note.sound_only.load(Ordering::SeqCst) {
            queue.clear_active();
            return true;
        }
        false
    }

    fn next_action(&self, anchor_ready: bool) -> NextAction {
        let mut queue = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let now = queue.now();
            if let Some(mut expired) = queue.take_pending_if(|note| note.expires.into_std() <= now)
            {
                expired.finish(Outcome::DropExpired);
                continue;
            }
            if let Some(mut disallowed) = queue.take_pending_if(|note| !note.allowed()) {
                disallowed.finish(Outcome::DropPolicy);
                continue;
            }
            if let Some(note) = queue.take_pending_if(|note| note.sound_only.load(Ordering::SeqCst))
            {
                return NextAction::AudioOnly {
                    note,
                    no_overlay_on_failure: false,
                };
            }
            if let Some(mut invalid) = queue.take_pending_if(|note| !note.duration.is_finite()) {
                invalid.finish(Outcome::DropInvalid);
                continue;
            }
            if !anchor_ready {
                if let Some(note) = queue.take_pending_if(|_| true) {
                    return NextAction::AudioOnly {
                        note,
                        no_overlay_on_failure: true,
                    };
                }
            }
            let Some(sample) = queue.sample_next(FADE_FRAME, native_display_duration) else {
                return NextAction::Empty;
            };
            return NextAction::Show {
                id: sample.id,
                card: NativeCard::from(sample.notification),
                alpha: sample.alpha,
                next_frame_in: sample.next_frame_in,
            };
        }
    }

    fn finish_active(&self, id: u64, outcome: Outcome, avatar_presented: bool) {
        let mut queue = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = queue.now();
        if let Some(note) = queue.active_mut(id) {
            note.avatar_deadline
                .get_or_insert(now + AVATAR_REFRESH_WINDOW);
            note.avatar_presented = avatar_presented;
            note.finish(outcome);
        }
    }

    fn finish_refresh(&self, id: u64, sent: bool) {
        let mut queue = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(note) = queue.active_mut(id) {
            if sent {
                note.avatar_presented = true;
            } else {
                note.avatar_refresh_skipped = true;
            }
        }
    }

    fn fail_active(&self, id: u64, outcome: Outcome) {
        let mut queue = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut note) = queue.clear_active_if(id) {
            note.finish(outcome);
        }
    }

    async fn notified(&self) {
        self.ready.notified().await;
    }
}

fn native_display_duration(note: &QueuedNotification) -> Duration {
    if note.duration <= 0.0 {
        DEFAULT_DISPLAY_TIME
    } else {
        Duration::from_secs_f64(note.duration.clamp(1.0, 30.0))
    }
}

pub(super) struct Selection {
    reason: OverlayReason,
    destination: Option<Destination>,
}

impl Selection {
    fn inactive(reason: OverlayReason) -> Self {
        Self {
            reason,
            destination: None,
        }
    }

    fn route(&self) -> Option<OverlayRoute> {
        self.destination
            .as_ref()
            .map(|destination| match destination {
                Destination::Native(_) => OverlayRoute::Native,
                Destination::Xsoverlay(..) => OverlayRoute::Xsoverlay,
            })
    }

    pub(super) fn ready_queue(&self) -> Option<&mpsc::Sender<QueuedNotification>> {
        match &self.destination {
            Some(Destination::Xsoverlay(tx, connected)) if connected.load(Ordering::SeqCst) => {
                Some(tx)
            }
            _ => None,
        }
    }

    pub(super) fn native_queue(&self) -> Option<&NativeQueue> {
        match &self.destination {
            Some(Destination::Native(queue)) => Some(queue),
            _ => None,
        }
    }

    pub(super) fn xsoverlay_selected(&self) -> bool {
        self.xsoverlay_session().is_some()
    }

    fn xsoverlay_session(&self) -> Option<&Arc<AtomicBool>> {
        match &self.destination {
            Some(Destination::Xsoverlay(_, connected)) => Some(connected),
            _ => None,
        }
    }

    fn same_xsoverlay_session(&self, session: &Arc<AtomicBool>) -> bool {
        self.xsoverlay_session()
            .is_some_and(|current| Arc::ptr_eq(current, session))
    }
}

#[derive(Clone)]
pub struct OverlayRouting(watch::Receiver<Selection>);

impl OverlayRouting {
    pub(super) fn xsoverlay_session(&self) -> Option<Arc<AtomicBool>> {
        self.borrow().xsoverlay_session().cloned()
    }

    pub fn status(&self) -> OverlayStatus {
        let selection = self.borrow();
        OverlayStatus {
            route: selection.route(),
            reason: selection.reason,
            ready: selection.native_queue().is_some() || selection.ready_queue().is_some(),
        }
    }

    pub(super) fn borrow(&self) -> watch::Ref<'_, Selection> {
        self.0.borrow()
    }

    pub(super) async fn wait_for_xsoverlay(&mut self) -> Option<Arc<AtomicBool>> {
        let state = self.0.wait_for(Selection::xsoverlay_selected).await.ok()?;
        state.xsoverlay_session().cloned()
    }

    pub(super) async fn wait_for_xsoverlay_end(&mut self, session: &Arc<AtomicBool>) {
        let _ = self
            .0
            .wait_for(|state| !state.same_xsoverlay_session(session))
            .await;
    }

    pub(super) fn with_xsoverlay_selected(
        &self,
        session: &Arc<AtomicBool>,
        action: impl FnOnce() -> bool,
    ) -> bool {
        let selection = self.borrow();
        selection.same_xsoverlay_session(session) && action()
    }
}

/// The route and destination queues are scoped to a single receive session.
pub struct OverlayService {
    pub routing: OverlayRouting,
    placement: watch::Sender<settings_page::SettingsValues>,
    stop: oneshot::Sender<()>,
    finished: oneshot::Receiver<()>,
}

fn clear_dashboard_waiting(waiting: &Mutex<Option<std::time::Instant>>) {
    *waiting.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

impl OverlayService {
    /// Start on the existing Tokio runtime. OpenVR stays on a dedicated OS thread.
    pub fn start(
        config: Config,
        http: Client,
        sound_only: Arc<AtomicBool>,
    ) -> (XsOverlaySender, Self) {
        let (commands, _commands_rx) = mpsc::unbounded_channel();
        let (_views_tx, views) = mpsc::unbounded_channel();
        Self::start_with_audio(
            config,
            http,
            sound_only,
            |_, _| false,
            false,
            commands,
            views,
            Arc::new(Mutex::new(None)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_audio(
        config: Config,
        http: Client,
        sound_only: Arc<AtomicBool>,
        play_audio: fn(&str, f64) -> bool,
        store_managed: bool,
        commands: impl Into<settings_page::SettingsInputSender>,
        views: mpsc::UnboundedReceiver<settings_page::SettingsSnapshot>,
        waiting: Arc<Mutex<Option<std::time::Instant>>>,
    ) -> (XsOverlaySender, Self) {
        super::overlay_trace::init();
        clear_dashboard_waiting(&waiting);
        let (placement, placement_rx) =
            watch::channel(settings_page::SettingsValues::from_config(&config));
        let mode = config.overlay_mode;
        let (routed_sender, routing, mut routes) = Routes::new(mode, http, sound_only);
        let (stop, stopping) = oneshot::channel();
        let (done, finished) = oneshot::channel();
        if mode == OverlayMode::Xsoverlay {
            routes.start_xsoverlay(OverlayReason::ExplicitXsoverlay, xsoverlay_loop);
        }
        let runtime = tokio::runtime::Handle::current();
        let dashboard = DashboardState::new(&config, commands, views, waiting);
        let host = HostConfig {
            mode,
            config,
            placement_updates: placement_rx,
            store_managed,
            play_audio,
        };
        if let Err(error) = std::thread::Builder::new()
            .name("openvr-overlay".into())
            .spawn(move || {
                runtime.block_on(routes.run_native_host(
                    host,
                    dashboard,
                    stopping,
                    LiveOpenVrSession::connect,
                    xsoverlay_loop,
                ));
                let _ = done.send(());
            })
        {
            eprintln!("Cannot start OpenVR overlay worker: {error}");
        }
        (
            routed_sender,
            Self {
                routing,
                placement,
                stop,
                finished,
            },
        )
    }

    /// Publish saved overlay mode and placement to the existing overlay host.
    pub fn configure(&self, config: &Config) {
        self.placement
            .send_replace(settings_page::SettingsValues::from_config(config));
    }

    /// Publish saved placement to the existing native overlay worker.
    pub fn configure_placement(&self, config: &Config) {
        self.configure(config);
    }

    /// Wait until the old destination can no longer receive or display notifications.
    pub async fn stop(self) -> bool {
        let _ = self.stop.send(());
        match time::timeout(STOP_TIMEOUT, self.finished).await {
            Ok(Ok(())) => true,
            Ok(Err(_)) => {
                eprintln!("Overlay worker exited without reporting completion");
                !Self::native_worker_active()
            }
            Err(_) => {
                eprintln!("Overlay worker did not stop within {STOP_TIMEOUT:?}");
                false
            }
        }
    }

    pub fn native_worker_active() -> bool {
        NATIVE_WORKER.load(Ordering::Acquire)
    }
}

struct Routes {
    selection: watch::Sender<Selection>,
    http: Client,
    sound_only: Arc<AtomicBool>,
    clock: SharedClock,
    xs_tasks: JoinSet<()>,
}

impl Routes {
    fn new(
        mode: OverlayMode,
        http: Client,
        sound_only: Arc<AtomicBool>,
    ) -> (XsOverlaySender, OverlayRouting, Self) {
        Self::new_with_clock(mode, http, sound_only, tokio_clock())
    }

    fn new_with_clock(
        mode: OverlayMode,
        http: Client,
        sound_only: Arc<AtomicBool>,
        clock: SharedClock,
    ) -> (XsOverlaySender, OverlayRouting, Self) {
        let (selection, rx) = watch::channel(Selection::inactive(match mode {
            OverlayMode::Disabled => OverlayReason::Disabled,
            OverlayMode::Xsoverlay => OverlayReason::ExplicitXsoverlay,
            _ => OverlayReason::ProbingNative,
        }));
        let routing = OverlayRouting(rx);
        let (mut routed_sender, unused_rx, _) =
            create_xsoverlay_channel(http.clone(), sound_only.clone());
        drop(unused_rx);
        routed_sender.routing = Some(routing.clone());
        let routes = Self {
            selection,
            http,
            sound_only,
            clock,
            xs_tasks: JoinSet::new(),
        };
        (routed_sender, routing, routes)
    }

    fn start_xsoverlay<F: Future<Output = ()> + Send + 'static>(
        &mut self,
        reason: OverlayReason,
        run: impl FnOnce(mpsc::Receiver<QueuedNotification>, Arc<AtomicBool>, XsOverlaySender) -> F,
    ) {
        let (sender, rx, connected) =
            create_xsoverlay_channel(self.http.clone(), self.sound_only.clone());
        let destination = Destination::Xsoverlay(sender.tx.clone(), connected.clone());
        self.xs_tasks.spawn(run(rx, connected, sender));
        self.selection.send_replace(Selection {
            reason,
            destination: Some(destination),
        });
    }

    async fn clear_xsoverlay(&mut self, reason: OverlayReason) {
        self.selection.send_replace(Selection::inactive(reason));
        self.xs_tasks.shutdown().await;
    }

    async fn stop(&mut self) {
        self.clear_xsoverlay(OverlayReason::Stopped).await;
    }

    fn ensure_xsoverlay<F: Future<Output = ()> + Send + 'static>(
        &mut self,
        reason: OverlayReason,
        log_fallback: bool,
        run_xs: &impl Fn(mpsc::Receiver<QueuedNotification>, Arc<AtomicBool>, XsOverlaySender) -> F,
    ) {
        if self.xs_tasks.is_empty() {
            if log_fallback {
                eprintln!("Native overlay unavailable ({reason:?}); selected XSOverlay");
            }
            self.start_xsoverlay(reason, run_xs);
        } else {
            // Keep the socket and queue across retries and mode transitions.
            self.selection
                .send_modify(|selection| selection.reason = reason);
        }
    }

    async fn apply_non_native_route<F: Future<Output = ()> + Send + 'static>(
        &mut self,
        mode: OverlayMode,
        native_reason: OverlayReason,
        run_xs: &impl Fn(mpsc::Receiver<QueuedNotification>, Arc<AtomicBool>, XsOverlaySender) -> F,
    ) {
        match mode {
            OverlayMode::Disabled => {
                self.clear_xsoverlay(OverlayReason::Disabled).await;
            }
            OverlayMode::Xsoverlay => {
                self.ensure_xsoverlay(OverlayReason::ExplicitXsoverlay, false, run_xs);
            }
            OverlayMode::Auto => {
                self.ensure_xsoverlay(native_reason, true, run_xs);
            }
            OverlayMode::Native => {
                self.clear_xsoverlay(native_reason).await;
            }
        }
    }

    async fn activate_notification<B, R>(
        &mut self,
        host: &HostConfig,
        overlays: &mut OverlaySlots<B>,
        renderer: &mut R,
        stopping: &mut oneshot::Receiver<()>,
    ) -> NotificationActivation
    where
        B: OverlayBackend<Error = OverlayError>,
        B::Notification: NotificationSurface,
        R: OverlayRenderer,
    {
        if let Err(error) = overlays.create_notification() {
            eprintln!("OpenVR notification overlay unavailable: {error}");
            return NotificationActivation::Failed(OverlayReason::NativeInitializationFailed);
        }
        let mut native = {
            let overlay = overlays
                .notification
                .value
                .as_mut()
                .expect("created notification");
            match NativeOverlay::activate(
                &host.config,
                host.placement_updates.clone(),
                host.play_audio,
                overlay,
            ) {
                Ok(native) => native,
                Err(reason) => {
                    overlays.notification.clear();
                    return NotificationActivation::Failed(reason);
                }
            }
        };
        self.clear_xsoverlay(OverlayReason::ProbingNative).await;
        if !matches!(
            stopping.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            overlays.notification.clear();
            return NotificationActivation::Stopped;
        }
        let queue = Arc::new(NativeQueue::with_clock(Arc::clone(&self.clock)));
        self.selection.send_replace(Selection {
            reason: OverlayReason::NativeReady,
            destination: Some(Destination::Native(queue.clone())),
        });
        let mut shown_id = None;
        let next_frame = {
            let overlay = overlays
                .notification
                .value
                .as_mut()
                .expect("created notification");
            let mut display = native.as_display(overlay, renderer);
            match step_native(&queue, &mut display, &mut shown_id) {
                Ok(wait) => wait.map(|delay| Instant::now() + delay),
                Err(reason) => {
                    self.selection
                        .send_replace(Selection::inactive(OverlayReason::Stopped));
                    overlays.notification.clear();
                    return NotificationActivation::Failed(reason);
                }
            }
        };
        NotificationActivation::Ready(ActiveNotification {
            native,
            queue,
            shown_id,
            next_frame,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_mode_in_session<B, R, F>(
        &mut self,
        host: &HostConfig,
        overlays: &mut OverlaySlots<B>,
        renderer: &mut R,
        active: &mut Option<ActiveNotification>,
        notification_retry: &mut Option<Instant>,
        stopping: &mut oneshot::Receiver<()>,
        run_xs: &impl Fn(mpsc::Receiver<QueuedNotification>, Arc<AtomicBool>, XsOverlaySender) -> F,
    ) -> SessionModeOutcome
    where
        B: OverlayBackend<Error = OverlayError>,
        B::Notification: NotificationSurface,
        R: OverlayRenderer,
        F: Future<Output = ()> + Send + 'static,
    {
        match host.mode {
            OverlayMode::Disabled | OverlayMode::Xsoverlay => {
                *active = None;
                overlays.notification.clear();
                *notification_retry = None;
                self.apply_non_native_route(host.mode, OverlayReason::Disabled, run_xs)
                    .await;
                SessionModeOutcome::Continue
            }
            OverlayMode::Native | OverlayMode::Auto => {
                if active.is_some() {
                    return SessionModeOutcome::Continue;
                }
                if host.mode == OverlayMode::Native && !self.xs_tasks.is_empty() {
                    self.clear_xsoverlay(OverlayReason::ProbingNative).await;
                    if !matches!(
                        stopping.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    ) {
                        return SessionModeOutcome::Stopped;
                    }
                }
                *notification_retry = None;
                match self
                    .activate_notification(host, overlays, renderer, stopping)
                    .await
                {
                    NotificationActivation::Ready(ready) => {
                        *active = Some(ready);
                        SessionModeOutcome::Continue
                    }
                    NotificationActivation::Failed(reason) => {
                        self.apply_non_native_route(host.mode, reason, run_xs).await;
                        *notification_retry = Some(Instant::now() + retry_delay(reason));
                        SessionModeOutcome::Continue
                    }
                    NotificationActivation::Stopped => SessionModeOutcome::Stopped,
                }
            }
        }
    }

    async fn deactivate_notification<B, F>(
        &mut self,
        mode: OverlayMode,
        overlays: &mut OverlaySlots<B>,
        active: &mut Option<ActiveNotification>,
        notification_retry: &mut Option<Instant>,
        reason: OverlayReason,
        run_xs: &impl Fn(mpsc::Receiver<QueuedNotification>, Arc<AtomicBool>, XsOverlaySender) -> F,
    ) where
        B: OverlayBackend,
        F: Future<Output = ()> + Send + 'static,
    {
        *active = None;
        overlays.notification.clear();
        self.apply_non_native_route(mode, reason, run_xs).await;
        *notification_retry = Some(Instant::now() + retry_delay(reason));
    }

    #[allow(clippy::too_many_arguments)]
    async fn wait_for_retry<F: Future<Output = ()> + Send + 'static>(
        &mut self,
        host: &mut HostConfig,
        mode_updates_closed: &mut bool,
        stopping: &mut oneshot::Receiver<()>,
        dashboard: &mut DashboardState,
        disconnected_reason: OverlayReason,
        delay: Duration,
        run_xs: &impl Fn(mpsc::Receiver<QueuedNotification>, Arc<AtomicBool>, XsOverlaySender) -> F,
    ) -> bool {
        let sleep = time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                _ = &mut *stopping => return false,
                _ = &mut sleep => return true,
                changed = host.placement_updates.changed(), if !*mode_updates_closed => {
                    match changed {
                        Ok(()) => {
                            let new_mode = host.placement_updates.borrow_and_update().overlay_mode;
                            if new_mode != host.mode {
                                host.mode = new_mode;
                                self.apply_non_native_route(host.mode, disconnected_reason, run_xs)
                                    .await;
                            }
                        }
                        Err(_) => *mode_updates_closed = true,
                    }
                }
                maybe_snapshot = dashboard.views.recv(), if !dashboard.views_closed => {
                    match maybe_snapshot {
                        Some(snapshot) => dashboard.apply_snapshot(snapshot),
                        None => dashboard.views_closed = true,
                    }
                }
            }
        }
    }

    async fn run_native_host<B, R, F>(
        mut self,
        mut host: HostConfig,
        mut dashboard: DashboardState,
        mut stopping: oneshot::Receiver<()>,
        mut connect_session: impl FnMut() -> Result<(B, R), OverlayReason>,
        run_xs: impl Fn(mpsc::Receiver<QueuedNotification>, Arc<AtomicBool>, XsOverlaySender) -> F,
    ) where
        B: OverlayBackend<Error = OverlayError>,
        B::Dashboard: DashboardSurface,
        B::Notification: NotificationSurface,
        R: OverlayRenderer,
        F: Future<Output = ()> + Send + 'static,
    {
        host.mode = host.placement_updates.borrow_and_update().overlay_mode;
        let mut mode_updates_closed = false;
        while matches!(
            stopping.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            dashboard.drain_views();
            let reason = match connect_session() {
                Ok((backend, mut renderer)) => {
                    let mut overlays = OverlaySlots::new_at(backend, (self.clock)());
                    if !host.store_managed {
                        overlays.backend.identify_registered_application();
                    }
                    dashboard.reset_surface();
                    if let Err(error) = overlays.create_dashboard() {
                        eprintln!(
                            "OpenVR dashboard unavailable; continuing without dashboard: {error}"
                        );
                    }
                    let exit = self
                        .run_host_session(
                            &mut host,
                            &mut mode_updates_closed,
                            &mut overlays,
                            &mut renderer,
                            &mut dashboard,
                            &mut stopping,
                            &run_xs,
                        )
                        .await;
                    drop(overlays);
                    drop(renderer);
                    dashboard.reset_surface();
                    match exit {
                        SessionExit::Stopped => break,
                        SessionExit::Disconnected => OverlayReason::NativeDisconnected,
                    }
                }
                Err(reason) => reason,
            };
            self.apply_non_native_route(host.mode, reason, &run_xs)
                .await;
            if !self
                .wait_for_retry(
                    &mut host,
                    &mut mode_updates_closed,
                    &mut stopping,
                    &mut dashboard,
                    reason,
                    retry_delay(reason),
                    &run_xs,
                )
                .await
            {
                break;
            }
        }
        self.stop().await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_host_session<B, R, F>(
        &mut self,
        host: &mut HostConfig,
        mode_updates_closed: &mut bool,
        overlays: &mut OverlaySlots<B>,
        renderer: &mut R,
        dashboard: &mut DashboardState,
        stopping: &mut oneshot::Receiver<()>,
        run_xs: &impl Fn(mpsc::Receiver<QueuedNotification>, Arc<AtomicBool>, XsOverlaySender) -> F,
    ) -> SessionExit
    where
        B: OverlayBackend<Error = OverlayError>,
        B::Dashboard: DashboardSurface,
        B::Notification: NotificationSurface,
        R: OverlayRenderer,
        F: Future<Output = ()> + Send + 'static,
    {
        let mut dashboard_retry = (self.clock)() + RETRY_DELAY;
        let mut active = None;
        let mut notification_retry = None;
        if matches!(
            self.apply_mode_in_session(
                host,
                overlays,
                renderer,
                &mut active,
                &mut notification_retry,
                stopping,
                run_xs,
            )
            .await,
            SessionModeOutcome::Stopped
        ) {
            return SessionExit::Stopped;
        }
        let mut check_tick = time::interval_at(Instant::now() + CHECK_INTERVAL, CHECK_INTERVAL);
        check_tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        let mut dashboard_tick = time::interval_at(
            Instant::now() + DASHBOARD_POLL_INTERVAL,
            DASHBOARD_POLL_INTERVAL,
        );
        dashboard_tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        loop {
            let queue_for_notify = active
                .as_ref()
                .filter(|n| n.shown_id.is_none())
                .map(|n| Arc::clone(&n.queue));
            let next_frame = active.as_ref().and_then(|n| n.next_frame);
            let retry_at = if active.is_none() {
                notification_retry
            } else {
                None
            };
            let dashboard_active = overlays
                .dashboard
                .value
                .as_ref()
                .is_some_and(DashboardSurface::is_active);
            tokio::select! {
                biased;
                _ = &mut *stopping => {
                    if active.is_some() {
                        self.selection
                            .send_replace(Selection::inactive(OverlayReason::Stopped));
                    }
                    return SessionExit::Stopped;
                }
                changed = host.placement_updates.changed(), if !*mode_updates_closed => {
                    match changed {
                        Ok(()) => {
                            let new_mode = host.placement_updates.borrow_and_update().overlay_mode;
                            if new_mode != host.mode {
                                host.mode = new_mode;
                                if matches!(
                                    self.apply_mode_in_session(
                                        host,
                                        overlays,
                                        renderer,
                                        &mut active,
                                        &mut notification_retry,
                                        stopping,
                                        run_xs,
                                    )
                                    .await,
                                    SessionModeOutcome::Stopped
                                ) {
                                    return SessionExit::Stopped;
                                }
                            } else if let Some(notif) = active.as_mut() {
                                let result = {
                                    let overlay = overlays
                                        .notification
                                        .value
                                        .as_mut()
                                        .expect("active notification");
                                    let mut display = notif.native.as_display(overlay, renderer);
                                    display.check()
                                };
                                if let Err(reason) = result {
                                    if overlays.session_disconnected_at((self.clock)(), CHECK_INTERVAL) {
                                        self.selection
                                            .send_replace(Selection::inactive(OverlayReason::Stopped));
                                        return SessionExit::Disconnected;
                                    }
                                    self.deactivate_notification(
                                        host.mode,
                                        overlays,
                                        &mut active,
                                        &mut notification_retry,
                                        reason,
                                        run_xs,
                                    )
                                    .await;
                                }
                            }
                        }
                        Err(_) => *mode_updates_closed = true,
                    }
                }
                _ = check_tick.tick() => {
                    if overlays.session_disconnected_at((self.clock)(), CHECK_INTERVAL) {
                        if active.is_some() {
                            self.selection
                                .send_replace(Selection::inactive(OverlayReason::Stopped));
                        }
                        return SessionExit::Disconnected;
                    }
                    step_host_dashboard(
                        overlays,
                        &mut dashboard_retry,
                        (self.clock)(),
                        dashboard,
                        renderer,
                    );
                    if let Some(notif) = active.as_mut() {
                        let result = {
                            let overlay = overlays
                                .notification
                                .value
                                .as_mut()
                                .expect("active notification");
                            let mut display = notif.native.as_display(overlay, renderer);
                            display.check().and_then(|()| {
                                if let Some(id) = notif.shown_id {
                                    if notif.queue.invalidate_active(id, display.anchor_ready()) {
                                        notif.shown_id = None;
                                        notif.next_frame = None;
                                        display.hide()?;
                                        notif.next_frame = step_native(
                                            &notif.queue,
                                            &mut display,
                                            &mut notif.shown_id,
                                        )?
                                        .map(|delay| Instant::now() + delay);
                                    }
                                }
                                Ok(())
                            })
                        };
                        if let Err(reason) = result {
                            if overlays.session_disconnected_at((self.clock)(), CHECK_INTERVAL) {
                                self.selection
                                    .send_replace(Selection::inactive(OverlayReason::Stopped));
                                return SessionExit::Disconnected;
                            }
                            self.deactivate_notification(
                                host.mode,
                                overlays,
                                &mut active,
                                &mut notification_retry,
                                reason,
                                run_xs,
                            )
                            .await;
                        }
                    }
                }
                _ = dashboard_tick.tick(), if dashboard_active => {
                    if overlays.session_disconnected_at((self.clock)(), CHECK_INTERVAL) {
                        if active.is_some() {
                            self.selection
                                .send_replace(Selection::inactive(OverlayReason::Stopped));
                        }
                        return SessionExit::Disconnected;
                    }
                    step_host_dashboard(
                        overlays,
                        &mut dashboard_retry,
                        (self.clock)(),
                        dashboard,
                        renderer,
                    );
                    if let Some(notif) = active.as_mut() {
                        let result = {
                            let overlay = overlays
                                .notification
                                .value
                                .as_mut()
                                .expect("active notification");
                            let mut display = notif.native.as_display(overlay, renderer);
                            display.check()
                        };
                        if let Err(reason) = result {
                            if overlays.session_disconnected_at((self.clock)(), CHECK_INTERVAL) {
                                self.selection
                                    .send_replace(Selection::inactive(OverlayReason::Stopped));
                                return SessionExit::Disconnected;
                            }
                            self.deactivate_notification(
                                host.mode,
                                overlays,
                                &mut active,
                                &mut notification_retry,
                                reason,
                                run_xs,
                            )
                            .await;
                        }
                    }
                }
                _ = async {
                    time::sleep_until(retry_at.expect("scheduled notification retry")).await;
                }, if retry_at.is_some() => {
                    if overlays.session_disconnected_at((self.clock)(), CHECK_INTERVAL) {
                        return SessionExit::Disconnected;
                    }
                    notification_retry = None;
                    if matches!(
                        self.apply_mode_in_session(
                            host,
                            overlays,
                            renderer,
                            &mut active,
                            &mut notification_retry,
                            stopping,
                            run_xs,
                        )
                        .await,
                        SessionModeOutcome::Stopped
                    ) {
                        return SessionExit::Stopped;
                    }
                }
                _ = async {
                    time::sleep_until(next_frame.expect("scheduled frame")).await;
                }, if next_frame.is_some() => {
                    let result = {
                        let notif = active.as_mut().expect("active notification");
                        let overlay = overlays
                            .notification
                            .value
                            .as_mut()
                            .expect("active notification");
                        let mut display = notif.native.as_display(overlay, renderer);
                        step_native(&notif.queue, &mut display, &mut notif.shown_id).map(|wait| {
                            notif.next_frame = wait.map(|delay| Instant::now() + delay);
                        })
                    };
                    if let Err(reason) = result {
                        if overlays.session_disconnected_at((self.clock)(), CHECK_INTERVAL) {
                            self.selection
                                .send_replace(Selection::inactive(OverlayReason::Stopped));
                            return SessionExit::Disconnected;
                        }
                        self.deactivate_notification(
                            host.mode,
                            overlays,
                            &mut active,
                            &mut notification_retry,
                            reason,
                            run_xs,
                        )
                        .await;
                    }
                }
                _ = async {
                    queue_for_notify
                        .as_ref()
                        .expect("active queue")
                        .notified()
                        .await;
                }, if queue_for_notify.is_some() => {
                    let result = {
                        let notif = active.as_mut().expect("active notification");
                        let overlay = overlays
                            .notification
                            .value
                            .as_mut()
                            .expect("active notification");
                        let mut display = notif.native.as_display(overlay, renderer);
                        step_native(&notif.queue, &mut display, &mut notif.shown_id).map(|wait| {
                            notif.next_frame = wait.map(|delay| Instant::now() + delay);
                        })
                    };
                    if let Err(reason) = result {
                        if overlays.session_disconnected_at((self.clock)(), CHECK_INTERVAL) {
                            self.selection
                                .send_replace(Selection::inactive(OverlayReason::Stopped));
                            return SessionExit::Disconnected;
                        }
                        self.deactivate_notification(
                            host.mode,
                            overlays,
                            &mut active,
                            &mut notification_retry,
                            reason,
                            run_xs,
                        )
                        .await;
                    }
                }
            }
        }
    }
    #[cfg(test)]
    async fn run_native_modes<N, F>(
        mut self,
        mode: OverlayMode,
        mut stopping: oneshot::Receiver<()>,
        mut connect: impl FnMut() -> Result<N, OverlayReason>,
        run_xs: impl Fn(mpsc::Receiver<QueuedNotification>, Arc<AtomicBool>, XsOverlaySender) -> F,
    ) where
        N: NativeDisplay,
        F: Future<Output = ()> + Send + 'static,
    {
        while matches!(
            stopping.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            let reason = match connect() {
                Ok(mut native) => {
                    self.clear_xsoverlay(OverlayReason::ProbingNative).await;
                    if !matches!(
                        stopping.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    ) {
                        break;
                    }
                    let queue = Arc::new(NativeQueue::with_clock(Arc::clone(&self.clock)));
                    self.selection.send_replace(Selection {
                        reason: OverlayReason::NativeReady,
                        destination: Some(Destination::Native(queue.clone())),
                    });
                    let failure = run_native(&mut native, &queue, &mut stopping).await;
                    self.selection
                        .send_replace(Selection::inactive(OverlayReason::Stopped));
                    let Some(reason) = failure else { break };
                    reason
                }
                Err(reason) => reason,
            };
            if mode == OverlayMode::Auto {
                if self.xs_tasks.is_empty() {
                    eprintln!("Native overlay unavailable ({reason:?}); selected XSOverlay");
                    self.start_xsoverlay(reason, &run_xs);
                } else {
                    // Keep the socket and queue across retries. Log once per fallback interval.
                    self.selection
                        .send_modify(|selection| selection.reason = reason);
                }
            } else {
                self.selection.send_replace(Selection::inactive(reason));
            }
            let delay = if reason == OverlayReason::NativeDisplayFailed {
                DISPLAY_RETRY_DELAY
            } else {
                RETRY_DELAY
            };
            tokio::select! {
                biased;
                _ = &mut stopping => break,
                _ = time::sleep(delay) => {}
            }
        }
        self.stop().await;
    }
}

struct NativeCard {
    title: String,
    content: String,
    sound_path: String,
    volume: f64,
    avatar: Option<Arc<Vec<u8>>>,
    profile_applied: bool,
    sender_source: &'static str,
    icon_source: &'static str,
    fetch_ms: Option<u128>,
    cache_hit: bool,
}

impl NativeCard {
    /// One trace line per card decision, without names, IDs, hashes or URLs.
    fn trace(&self, phase: &str) {
        super::overlay_trace::log(|| {
            let fetch_ms = self
                .fetch_ms
                .map_or_else(|| "none".into(), |value| value.to_string());
            format!(
                "sender_card phase={phase} sender_source={} icon_source={} fetch_ms={fetch_ms} cache_hit={}",
                self.sender_source, self.icon_source, self.cache_hit
            )
        });
    }
}

impl From<&QueuedNotification> for NativeCard {
    fn from(note: &QueuedNotification) -> Self {
        // Any finished result is used when a card is first drawn. The 800 ms window
        // (see `poll_active`) only limits replacing a card that is already visible.
        let profile = note
            .avatar
            .as_ref()
            .and_then(|entry| match &*entry.borrow() {
                super::avatar::Status::Ready(profile) => Some(profile.clone()),
                _ => None,
            });
        // A nickname in the RPC event is newer than any cached member lookup.
        let nickname = profile
            .as_ref()
            .filter(|_| note.sender_source != super::SENDER_SOURCE_RPC_MEMBER)
            .and_then(|profile| profile.nickname.as_deref())
            .map(|name| crate::discord::notifier::safe_text(name, 256))
            .filter(|name| !name.is_empty());
        let sender_source = if nickname.is_some() {
            "rest-member"
        } else {
            note.sender_source
        };
        let title = nickname
            .or_else(|| note.sender_name.clone())
            .unwrap_or_else(|| note.title.clone());
        Self {
            title: title.clone(),
            content: if note.distinct_title && !note.title.is_empty() {
                format!("{}\n{}", note.title, note.content)
            } else {
                note.content.clone()
            },
            sound_path: note.sound_path.clone(),
            volume: note.volume,
            avatar: profile.as_ref().and_then(|profile| profile.bytes.clone()),
            profile_applied: profile.is_some(),
            sender_source,
            icon_source: profile
                .as_ref()
                .map_or("default", |profile| profile.icon_source),
            fetch_ms: profile.as_ref().map(|profile| profile.fetch_ms),
            cache_hit: note.avatar_cache_hit,
        }
    }
}

#[cfg(test)]
pub(crate) fn native_card_texts(note: &QueuedNotification) -> (String, String) {
    let card = NativeCard::from(note);
    (card.title, card.content)
}

trait NativeDisplay {
    fn check(&mut self) -> Result<(), OverlayReason>;
    fn show(&mut self, card: &NativeCard, alpha: f32) -> Result<(), OverlayReason>;
    /// Replace the visible card. Returns whether anything was transmitted.
    fn refresh(&mut self, card: &NativeCard) -> Result<bool, OverlayReason> {
        self.show(card, 1.0).map(|()| true)
    }
    fn hide(&mut self) -> Result<(), OverlayReason>;
    fn fade(&mut self, _alpha: f32) -> Result<(), OverlayReason> {
        Ok(())
    }
    fn anchor_ready(&self) -> bool {
        true
    }
    fn play_audio(&self, _card: &NativeCard) -> bool {
        false
    }
    #[cfg(test)]
    fn dashboard_active(&self) -> bool {
        false
    }
}

trait DashboardSurface: DashboardEventSource {
    fn is_active(&self) -> bool;
    fn upload_panel(&self, frame: &overlay_render::RgbaFrame) -> Result<(), OverlayError>;
    fn upload_thumbnail(&self, frame: &overlay_render::RgbaFrame) -> Result<(), OverlayError>;
    fn set_cursor_position(&self, _position: [f32; 2]) -> Result<(), OverlayError> {
        Ok(())
    }
    fn hide_cursor(&self) -> Result<(), OverlayError> {
        Ok(())
    }
}

impl DashboardSurface for OpenVrDashboard {
    fn is_active(&self) -> bool {
        OpenVrDashboard::is_active(self)
    }

    fn upload_panel(&self, frame: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
        OpenVrDashboard::upload_panel(self, frame)
    }

    fn upload_thumbnail(&self, frame: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
        OpenVrDashboard::upload_thumbnail(self, frame)
    }

    fn set_cursor_position(&self, position: [f32; 2]) -> Result<(), OverlayError> {
        OpenVrDashboard::set_cursor_position(self, position)
    }

    fn hide_cursor(&self) -> Result<(), OverlayError> {
        OpenVrDashboard::hide_cursor(self)
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingFocusChange {
    from: settings_page::SettingId,
    to: settings_page::SettingId,
    changed_at: std::time::Instant,
}

#[derive(Default)]
struct DashboardUploadTiming {
    last_panel_hash: Option<u64>,
    pending_focus_change: Option<PendingFocusChange>,
    panel_retry: Option<std::time::Instant>,
    thumbnail_retry: Option<std::time::Instant>,
    thumbnail_attempted: bool,
    overlay_visible: Option<bool>,
    dashboard_visible: Option<bool>,
    cursor_position: Option<[f32; 2]>,
}

fn format_focus_upload_latency(
    from: settings_page::SettingId,
    to: settings_page::SettingId,
    elapsed: Duration,
) -> String {
    let delay_us = elapsed.as_micros();
    let delay_ms = elapsed.as_secs_f64() * 1000.0;
    format!(
        "focus_upload_latency from={from:?} to={to:?} delay_ms={delay_ms:.3} delay_us={delay_us}"
    )
}

fn apply_dashboard_snapshot(
    page: &mut settings_page::SettingsPage,
    regions: &mut Vec<settings_page::HitRegion>,
    waiting: &mut Option<std::time::Instant>,
    snapshot: settings_page::SettingsSnapshot,
) {
    if snapshot.command_response && snapshot.response_id != page.pending_request {
        return;
    }
    if snapshot.revision < page.saved_revision() {
        if snapshot.command_response {
            *waiting = None;
            *page = page.discard_unsaved();
            page.pending_request = None;
            *regions = overlay_render::dashboard_hit_regions(page);
        }
        return;
    }
    let pending = page.pending_request;
    let pending_edits = page.pending_edits.clone();
    let local = (!snapshot.command_response)
        .then(|| page.pending_save_patch(&settings_page::SettingsPatch::default()));
    if snapshot.command_response {
        *waiting = None;
    }
    *page = page.with_saved_snapshot(
        snapshot.revision,
        snapshot.values,
        snapshot.recovery_status,
        snapshot.warning,
    );
    if let Some(local) = local {
        local.apply_to_values(&mut page.values);
        page.pending_request = pending;
        page.pending_edits = pending_edits;
    }
    page.last_error = snapshot.error;
    *regions = overlay_render::dashboard_hit_regions(page);
}
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn step_dashboard_with<D: DashboardSurface, C>(
    dashboard: &mut D,
    page: &mut settings_page::SettingsPage,
    input: &mut settings_page::DashboardInput,
    regions: &mut Vec<settings_page::HitRegion>,
    commands: &impl settings_page::DashboardCommandSink,
    views: &mut mpsc::UnboundedReceiver<settings_page::SettingsSnapshot>,
    waiting: &mut Option<std::time::Instant>,
    last_rendered_page: &mut Option<settings_page::SettingsPage>,
    thumbnail_uploaded: &mut bool,
    timing: &mut DashboardUploadTiming,
    ctx: &mut C,
    mut render_panel: impl FnMut(
        &mut C,
        &settings_page::SettingsPage,
        &[settings_page::HitRegion],
    ) -> overlay_render::RgbaFrame,
    render_thumbnail: impl FnMut(&mut C) -> overlay_render::RgbaFrame,
) {
    step_dashboard_with_panel(
        dashboard,
        page,
        input,
        regions,
        commands,
        views,
        waiting,
        last_rendered_page,
        thumbnail_uploaded,
        timing,
        ctx,
        |ctx, page, regions, use_frame| {
            let frame = render_panel(ctx, page, regions);
            use_frame(&frame);
        },
        render_thumbnail,
    );
}

#[allow(clippy::too_many_arguments)]
fn step_dashboard_with_panel<D: DashboardSurface, C>(
    dashboard: &mut D,
    page: &mut settings_page::SettingsPage,
    input: &mut settings_page::DashboardInput,
    regions: &mut Vec<settings_page::HitRegion>,
    commands: &impl settings_page::DashboardCommandSink,
    views: &mut mpsc::UnboundedReceiver<settings_page::SettingsSnapshot>,
    waiting: &mut Option<std::time::Instant>,
    last_rendered_page: &mut Option<settings_page::SettingsPage>,
    thumbnail_uploaded: &mut bool,
    timing: &mut DashboardUploadTiming,
    ctx: &mut C,
    mut with_panel: impl FnMut(
        &mut C,
        &settings_page::SettingsPage,
        &[settings_page::HitRegion],
        &mut dyn FnMut(&overlay_render::RgbaFrame),
    ),
    mut render_thumbnail: impl FnMut(&mut C) -> overlay_render::RgbaFrame,
) {
    while let Ok(snapshot) = views.try_recv() {
        apply_dashboard_snapshot(page, regions, waiting, snapshot);
    }

    if waiting.is_some_and(|started| started.elapsed() >= DASHBOARD_COMMAND_TIMEOUT) {
        *waiting = None;
        // Keep the pending ID and draft: a timeout does not cancel a save.
        *regions = overlay_render::dashboard_hit_regions(page);
        page.last_warning = None;
        page.last_error = Some("操作がタイムアウトしました。状態を確認してください。".into());
    }
    let mut events = Vec::new();
    dashboard.poll_dashboard_events(|event| {
        if matches!(event, super::DashboardEvent::Move { .. })
            && matches!(events.last(), Some(super::DashboardEvent::Move { .. }))
        {
            events.pop();
        }
        events.push(event);
    });
    for event in events {
        match event {
            super::DashboardEvent::Shown => {
                timing.overlay_visible = Some(true);
                *last_rendered_page = None;
                timing.last_panel_hash = None;
                timing.pending_focus_change = None;
                continue;
            }
            super::DashboardEvent::Activated => {
                timing.dashboard_visible = Some(true);
                *last_rendered_page = None;
                timing.last_panel_hash = None;
                timing.pending_focus_change = None;
                continue;
            }
            super::DashboardEvent::Hidden => {
                timing.overlay_visible = Some(false);
                timing.pending_focus_change = None;
                timing.cursor_position = None;
                continue;
            }
            super::DashboardEvent::Deactivated => {
                timing.dashboard_visible = Some(false);
                timing.pending_focus_change = None;
                timing.cursor_position = None;
                continue;
            }
            super::DashboardEvent::Move { position, .. }
            | super::DashboardEvent::Down { position, .. }
            | super::DashboardEvent::Up { position, .. } => {
                timing.cursor_position = Some(position);
            }
            super::DashboardEvent::FocusLost => {
                timing.cursor_position = None;
            }
            _ => {}
        }
        let browsing = matches!(
            event,
            super::DashboardEvent::Move { .. } | super::DashboardEvent::FocusLost
        ) || matches!(event, super::DashboardEvent::Scroll { delta: [x, y], .. } if y.abs() >= x.abs());
        if waiting.is_some() && !browsing {
            continue;
        }
        let previous_focus = page.focused();
        let previous_tab = page.active_tab();
        let mut outcome = settings_page::apply_dashboard_event(input, page, regions, event);
        if previous_focus != outcome.page.focused() {
            let next_focus = outcome.page.focused();
            match &mut timing.pending_focus_change {
                Some(pending) => pending.to = next_focus,
                None => {
                    timing.pending_focus_change = Some(PendingFocusChange {
                        from: previous_focus,
                        to: next_focus,
                        changed_at: std::time::Instant::now(),
                    });
                }
            }
            super::overlay_trace::log(|| format!("focus {previous_focus:?} -> {next_focus:?}"));
        }
        if let Some(settings_page::SettingsCommand::SaveSettings(patch)) = &outcome.command {
            outcome.page.pending_edits = outcome.page.pending_save_patch(patch);
        }
        let submitted = outcome
            .command
            .map(|command| commands.submit(&outcome.page, command));
        if let Some(Err(error)) = &submitted {
            page.last_error = Some(error.clone());
            continue;
        }
        *input = outcome.input;
        *page = outcome.page;
        if page.active_tab() != previous_tab {
            *regions = overlay_render::dashboard_hit_regions(page);
        }
        if let Some(Ok(id)) = submitted {
            page.pending_request = id;
            *waiting = Some(std::time::Instant::now());
            page.last_warning = Some("操作中…".into());
        }
    }

    let now = std::time::Instant::now();
    let hidden = timing.overlay_visible == Some(false) || timing.dashboard_visible == Some(false);
    if !*thumbnail_uploaded
        && (!hidden || !timing.thumbnail_attempted)
        && timing
            .thumbnail_retry
            .is_none_or(|deadline| now >= deadline)
    {
        timing.thumbnail_attempted = true;
        let thumb = render_thumbnail(ctx);
        match dashboard.upload_thumbnail(&thumb) {
            Ok(()) => {
                *thumbnail_uploaded = true;
                timing.thumbnail_retry = None;
            }
            Err(error) => {
                eprintln!("Dashboard thumbnail upload failed: {error}");
                timing.thumbnail_retry = Some(std::time::Instant::now() + DASHBOARD_UPLOAD_RETRY);
            }
        }
    }

    if hidden || !dashboard.is_active() {
        timing.cursor_position = None;
        if let Err(error) = dashboard.hide_cursor() {
            eprintln!("Dashboard cursor hide failed: {error}");
        }
        return;
    }

    match timing.cursor_position {
        Some(position) => {
            if let Err(error) = dashboard.set_cursor_position(position) {
                eprintln!("Dashboard cursor update failed: {error}");
            }
        }
        None => {
            if let Err(error) = dashboard.hide_cursor() {
                eprintln!("Dashboard cursor hide failed: {error}");
            }
        }
    }

    if last_rendered_page.as_ref() != Some(page)
        && timing.panel_retry.is_none_or(|deadline| now >= deadline)
    {
        let previous_hash = timing.last_panel_hash;
        let mut upload_result: Option<Result<Option<u64>, OverlayError>> = None;
        with_panel(ctx, page, regions, &mut |frame| {
            let hash = frame.content_hash();
            if previous_hash == Some(hash) {
                upload_result = Some(Ok(None));
                return;
            }
            upload_result = Some(dashboard.upload_panel(frame).map(|()| Some(hash)));
        });
        match upload_result.expect("panel renderer must supply a frame") {
            Ok(Some(hash)) => {
                *last_rendered_page = Some(page.clone());
                timing.last_panel_hash = Some(hash);
                timing.panel_retry = None;
                if let Some(pending) = timing.pending_focus_change.take() {
                    let elapsed = pending.changed_at.elapsed();
                    super::overlay_trace::log(|| {
                        format_focus_upload_latency(pending.from, pending.to, elapsed)
                    });
                }
            }
            Ok(None) => {
                *last_rendered_page = Some(page.clone());
                timing.pending_focus_change = None;
                timing.panel_retry = None;
            }
            Err(error) => {
                eprintln!("Dashboard panel upload failed: {error}");
                timing.panel_retry = Some(std::time::Instant::now() + DASHBOARD_UPLOAD_RETRY);
            }
        }
    }
}

trait NotificationSurface {
    fn set_width(&self, meters: f32) -> Result<(), OverlayError>;
    fn set_transform(&self, transform: OverlayTransform) -> Result<(), OverlayError>;
    fn controller_indices(&self) -> (Option<u32>, Option<u32>);
    fn probe_display(&self) -> Result<(), OverlayError>;
    fn present_card(
        &mut self,
        opacity: f32,
        render: &mut dyn FnMut() -> overlay_render::RgbaFrame,
    ) -> Result<(), OverlayReason>;
    fn set_alpha(&self, alpha: f32) -> Result<(), OverlayError>;
    fn hide_overlay(&mut self) -> Result<(), OverlayReason>;
}

impl NotificationSurface for OpenVrOverlay {
    fn set_width(&self, meters: f32) -> Result<(), OverlayError> {
        OpenVrOverlay::set_width(self, meters)
    }

    fn set_transform(&self, transform: OverlayTransform) -> Result<(), OverlayError> {
        OpenVrOverlay::set_transform(self, transform)
    }

    fn controller_indices(&self) -> (Option<u32>, Option<u32>) {
        OpenVrOverlay::controller_indices(self)
    }

    fn probe_display(&self) -> Result<(), OverlayError> {
        OpenVrOverlay::probe_display(self)
    }

    fn present_card(
        &mut self,
        opacity: f32,
        render: &mut dyn FnMut() -> overlay_render::RgbaFrame,
    ) -> Result<(), OverlayReason> {
        self.present(Some(opacity), || Ok(render()))
            .map(|_| ())
            .map_err(|_| OverlayReason::NativeDisplayFailed)
    }

    fn set_alpha(&self, alpha: f32) -> Result<(), OverlayError> {
        OpenVrOverlay::set_alpha(self, alpha)
    }

    fn hide_overlay(&mut self) -> Result<(), OverlayReason> {
        self.present(None, || unreachable!("hidden overlays do not render"))
            .map(|_| ())
            .map_err(|_| OverlayReason::NativeDisplayFailed)
    }
}

trait OverlayRenderer {
    fn render_panel(
        &mut self,
        page: &settings_page::SettingsPage,
        regions: &[settings_page::HitRegion],
    ) -> overlay_render::RgbaFrame;
    fn with_panel_frame(
        &mut self,
        page: &settings_page::SettingsPage,
        regions: &[settings_page::HitRegion],
        use_frame: &mut dyn FnMut(&overlay_render::RgbaFrame),
    ) {
        let frame = self.render_panel(page, regions);
        use_frame(&frame);
    }
    fn render_thumbnail(&mut self) -> overlay_render::RgbaFrame;
    fn render_notification(&mut self, title: &str, content: &str) -> overlay_render::RgbaFrame;
    fn render_notification_with_avatar(
        &mut self,
        title: &str,
        content: &str,
        _avatar: Option<&[u8]>,
    ) -> overlay_render::RgbaFrame {
        self.render_notification(title, content)
    }
}

impl OverlayRenderer for overlay_render::OverlayFonts {
    fn render_panel(
        &mut self,
        page: &settings_page::SettingsPage,
        regions: &[settings_page::HitRegion],
    ) -> overlay_render::RgbaFrame {
        overlay_render::render_settings_page_with_fonts(self, page, regions)
    }

    fn with_panel_frame(
        &mut self,
        page: &settings_page::SettingsPage,
        regions: &[settings_page::HitRegion],
        use_frame: &mut dyn FnMut(&overlay_render::RgbaFrame),
    ) {
        let frame = self.render_settings_page_cached(page, regions);
        use_frame(frame);
    }

    fn render_thumbnail(&mut self) -> overlay_render::RgbaFrame {
        overlay_render::render_dashboard_thumbnail(Some(self))
    }

    fn render_notification(&mut self, title: &str, content: &str) -> overlay_render::RgbaFrame {
        overlay_render::render_notification(self, title, content)
    }
    fn render_notification_with_avatar(
        &mut self,
        title: &str,
        content: &str,
        avatar: Option<&[u8]>,
    ) -> overlay_render::RgbaFrame {
        overlay_render::render_notification_with_avatar(self, title, content, avatar)
    }
}

trait PlacementTarget {
    fn width(&mut self, width: f32) -> Result<(), OverlayReason>;
    fn transform(&mut self, transform: OverlayTransform) -> Result<(), OverlayReason>;
    fn controllers(&self) -> (Option<u32>, Option<u32>);
    fn hide_placement(&mut self) -> Result<(), OverlayReason>;
}

impl<N: NotificationSurface> PlacementTarget for N {
    fn width(&mut self, width: f32) -> Result<(), OverlayReason> {
        self.set_width(width)
            .map_err(|_| OverlayReason::NativeDisplayFailed)
    }
    fn transform(&mut self, transform: OverlayTransform) -> Result<(), OverlayReason> {
        self.set_transform(transform)
            .map_err(|_| OverlayReason::NativeDisplayFailed)
    }
    fn controllers(&self) -> (Option<u32>, Option<u32>) {
        self.controller_indices()
    }
    fn hide_placement(&mut self) -> Result<(), OverlayReason> {
        self.hide_overlay()
    }
}

struct HostConfig {
    mode: OverlayMode,
    config: Config,
    placement_updates: watch::Receiver<settings_page::SettingsValues>,
    store_managed: bool,
    play_audio: fn(&str, f64) -> bool,
}

struct DashboardState {
    page: settings_page::SettingsPage,
    input: settings_page::DashboardInput,
    regions: Vec<settings_page::HitRegion>,
    commands: settings_page::SettingsInputSender,
    views: mpsc::UnboundedReceiver<settings_page::SettingsSnapshot>,
    views_closed: bool,
    waiting: Arc<Mutex<Option<std::time::Instant>>>,
    last_rendered_page: Option<settings_page::SettingsPage>,
    thumbnail_uploaded: bool,
    timing: DashboardUploadTiming,
}

impl DashboardState {
    fn new(
        config: &Config,
        commands: impl Into<settings_page::SettingsInputSender>,
        views: mpsc::UnboundedReceiver<settings_page::SettingsSnapshot>,
        waiting: Arc<Mutex<Option<std::time::Instant>>>,
    ) -> Self {
        let page = settings_page::SettingsPage::from_config(config);
        let regions = overlay_render::dashboard_hit_regions(&page);
        Self {
            page,
            input: settings_page::DashboardInput::default(),
            regions,
            commands: commands.into(),
            views,
            views_closed: false,
            waiting,
            last_rendered_page: None,
            thumbnail_uploaded: false,
            timing: DashboardUploadTiming::default(),
        }
    }
}

impl DashboardState {
    fn apply_snapshot(&mut self, snapshot: settings_page::SettingsSnapshot) {
        let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        apply_dashboard_snapshot(&mut self.page, &mut self.regions, &mut waiting, snapshot);
    }

    fn drain_views(&mut self) {
        if self.views_closed {
            return;
        }
        loop {
            match self.views.try_recv() {
                Ok(snapshot) => self.apply_snapshot(snapshot),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.views_closed = true;
                    break;
                }
            }
        }
    }

    fn reset_surface(&mut self) {
        self.input = settings_page::DashboardInput::default();
        self.last_rendered_page = None;
        self.thumbnail_uploaded = false;
        self.timing = DashboardUploadTiming::default();
    }

    fn step<D: DashboardSurface, R: OverlayRenderer>(
        &mut self,
        dashboard: &mut D,
        renderer: &mut R,
    ) {
        let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        step_dashboard_with_panel(
            dashboard,
            &mut self.page,
            &mut self.input,
            &mut self.regions,
            &self.commands,
            &mut self.views,
            &mut waiting,
            &mut self.last_rendered_page,
            &mut self.thumbnail_uploaded,
            &mut self.timing,
            renderer,
            OverlayRenderer::with_panel_frame,
            OverlayRenderer::render_thumbnail,
        );
    }
}

enum SessionModeOutcome {
    Continue,
    Stopped,
}

enum SessionExit {
    Stopped,
    Disconnected,
}

struct ActiveNotification {
    native: NativeOverlay,
    queue: Arc<NativeQueue>,
    shown_id: Option<u64>,
    next_frame: Option<Instant>,
}

enum NotificationActivation {
    Ready(ActiveNotification),
    Failed(OverlayReason),
    Stopped,
}

fn retry_delay(reason: OverlayReason) -> Duration {
    if reason == OverlayReason::NativeDisplayFailed {
        DISPLAY_RETRY_DELAY
    } else {
        RETRY_DELAY
    }
}

fn step_host_dashboard<B, R>(
    overlays: &mut OverlaySlots<B>,
    dashboard_retry: &mut std::time::Instant,
    now: std::time::Instant,
    dashboard: &mut DashboardState,
    renderer: &mut R,
) where
    B: OverlayBackend<Error = OverlayError>,
    B::Dashboard: DashboardSurface,
    R: OverlayRenderer,
{
    let mut retry_state = None;
    retry_dashboard(&mut overlays.dashboard.value, dashboard_retry, now, || {
        let result = overlays.backend.create_dashboard();
        retry_state = Some(if result.is_ok() {
            SlotState::Ready
        } else {
            SlotState::Failed
        });
        result
    });
    if let Some(state) = retry_state {
        overlays.dashboard.state = state;
        if state == SlotState::Ready {
            dashboard.reset_surface();
        }
    }
    if let Some(surface) = overlays.dashboard.value.as_mut() {
        dashboard.step(surface, renderer);
    } else {
        dashboard.drain_views();
    }
}

struct LiveOpenVrSession {
    // Field order drops the OpenVR session before clearing NATIVE_WORKER.
    session: OpenVrSession,
    _worker: NativeWorker,
}

impl LiveOpenVrSession {
    fn connect() -> Result<(Self, overlay_render::OverlayFonts), OverlayReason> {
        if cfg!(test) {
            return Err(OverlayReason::SteamVrUnavailable);
        }
        if NATIVE_WORKER.swap(true, Ordering::AcqRel) {
            return Err(OverlayReason::NativeInitializationFailed);
        }
        let worker = NativeWorker;
        let session = OpenVrSession::connect()?;
        let fonts = overlay_render::OverlayFonts::load_windows()
            .map_err(|_| OverlayReason::NativeInitializationFailed)?;
        Ok((
            Self {
                session,
                _worker: worker,
            },
            fonts,
        ))
    }
}

impl OverlayBackend for LiveOpenVrSession {
    type Notification = OpenVrOverlay;
    type Dashboard = OpenVrDashboard;
    type Error = OverlayError;

    fn create_notification(&self) -> Result<Self::Notification, Self::Error> {
        self.session.create_notification()
    }

    fn create_dashboard(&self) -> Result<Self::Dashboard, Self::Error> {
        self.session.create_dashboard()
    }

    fn identify_registered_application(&self) {
        self.session.identify_registered_application();
    }

    fn quit_requested(&self) -> bool {
        self.session.quit_requested()
    }

    fn steamvr_process_running(&self) -> Option<bool> {
        self.session.steamvr_process_running()
    }
}
struct LivePlacement {
    opacity: f32,
    anchor: OverlayAnchor,
    transform: OverlayTransform,
    device_index: Option<u32>,
}

impl LivePlacement {
    fn from_config(config: &Config) -> Result<Self, OverlayReason> {
        let p = overlay_placement(config, Some(0), Some(0))
            .map_err(|_| OverlayReason::NativeDisplayFailed)?
            .ok_or(OverlayReason::NativeDisplayFailed)?;
        Ok(Self {
            opacity: p.opacity,
            anchor: config.overlay_anchor,
            transform: p.transform,
            device_index: None,
        })
    }
    fn apply(
        &mut self,
        config: &Config,
        target: &mut impl PlacementTarget,
    ) -> Result<(), OverlayReason> {
        let p = overlay_placement(config, Some(0), Some(0))
            .map_err(|_| OverlayReason::NativeDisplayFailed)?
            .ok_or(OverlayReason::NativeDisplayFailed)?;
        target.width(p.width_m)?;
        let (left, right) = target.controllers();
        let index = match config.overlay_anchor {
            OverlayAnchor::Left => left,
            OverlayAnchor::Right => right,
            _ => None,
        };
        match (config.overlay_anchor, index, p.transform) {
            (
                OverlayAnchor::Left | OverlayAnchor::Right,
                Some(device_index),
                OverlayTransform::TrackedDeviceRelative { matrix, .. },
            ) => target.transform(OverlayTransform::TrackedDeviceRelative {
                device_index,
                matrix,
            })?,
            (OverlayAnchor::Left | OverlayAnchor::Right, _, _) => target.hide_placement()?,
            (_, _, transform) => target.transform(transform)?,
        }
        self.opacity = p.opacity;
        self.anchor = config.overlay_anchor;
        self.transform = p.transform;
        self.device_index = index;
        Ok(())
    }
}

fn retry_dashboard<T>(
    dashboard: &mut Option<T>,
    deadline: &mut std::time::Instant,
    now: std::time::Instant,
    create: impl FnOnce() -> Result<T, OverlayError>,
) {
    if dashboard.is_none() && now >= *deadline {
        *deadline = now + RETRY_DELAY;
        match create() {
            Ok(value) => *dashboard = Some(value),
            Err(error) => eprintln!("OpenVR dashboard retry failed: {error}"),
        }
    }
}

/// Notification-only overlay state; session and dashboard ownership live in the outer host loop.
struct NativeOverlay {
    placement: LivePlacement,
    placement_updates: watch::Receiver<settings_page::SettingsValues>,
    play_audio: fn(&str, f64) -> bool,
    last_size: Option<(u32, u32)>,
}

impl NativeOverlay {
    fn activate<N: NotificationSurface>(
        config: &Config,
        mut placement_updates: watch::Receiver<settings_page::SettingsValues>,
        play_audio: fn(&str, f64) -> bool,
        overlay: &mut N,
    ) -> Result<Self, OverlayReason> {
        let mut effective_config = config.clone();
        placement_updates
            .borrow_and_update()
            .apply_to_config(&mut effective_config);
        let placement = overlay_placement(&effective_config, Some(0), Some(0))
            .map_err(|_| OverlayReason::NativeInitializationFailed)?
            .ok_or(OverlayReason::NativeInitializationFailed)?;
        overlay
            .set_width(placement.width_m)
            .and_then(|()| overlay.set_transform(placement.transform))
            .map_err(|_| OverlayReason::NativeInitializationFailed)?;
        let mut native = Self {
            placement: LivePlacement::from_config(&effective_config)?,
            placement_updates,
            play_audio,
            last_size: None,
        };
        native.refresh_controller(overlay)?;
        overlay
            .probe_display()
            .map_err(|_| OverlayReason::NativeDisplayFailed)?;
        Ok(native)
    }

    fn check<N: NotificationSurface>(&mut self, overlay: &mut N) -> Result<(), OverlayReason> {
        if self.placement_updates.has_changed().unwrap_or(false) {
            let values = self.placement_updates.borrow_and_update().clone();
            let mut config = Config::default();
            values.apply_to_config(&mut config);
            self.placement.apply(&config, overlay)?;
        }
        self.refresh_controller(overlay)
    }

    fn refresh_controller<N: NotificationSurface>(
        &mut self,
        overlay: &mut N,
    ) -> Result<(), OverlayReason> {
        let (left, right) = match self.placement.anchor {
            OverlayAnchor::Left | OverlayAnchor::Right => overlay.controller_indices(),
            _ => return Ok(()),
        };
        let index = if self.placement.anchor == OverlayAnchor::Left {
            left
        } else {
            right
        };
        let mut device_index = self.placement.device_index;
        refresh_controller_index(
            &mut device_index,
            index,
            self.placement.transform,
            |transform| {
                if let Some(transform) = transform {
                    overlay
                        .set_transform(transform)
                        .map_err(|_| OverlayReason::NativeDisplayFailed)
                } else {
                    overlay.hide_overlay()
                }
            },
        )?;
        self.placement.device_index = device_index;
        Ok(())
    }

    fn anchor_ready(&self) -> bool {
        !matches!(
            self.placement.anchor,
            OverlayAnchor::Left | OverlayAnchor::Right
        ) || self.placement.device_index.is_some()
    }

    fn as_display<'a, N: NotificationSurface, R: OverlayRenderer>(
        &'a mut self,
        overlay: &'a mut N,
        renderer: &'a mut R,
    ) -> NativeOverlayDisplay<'a, N, R> {
        NativeOverlayDisplay {
            native: self,
            overlay,
            renderer,
        }
    }
}

fn refresh_controller_index(
    previous: &mut Option<u32>,
    index: Option<u32>,
    transform: OverlayTransform,
    mut apply: impl FnMut(Option<OverlayTransform>) -> Result<(), OverlayReason>,
) -> Result<(), OverlayReason> {
    if index != *previous {
        if let (Some(device_index), OverlayTransform::TrackedDeviceRelative { matrix, .. }) =
            (index, transform)
        {
            apply(Some(OverlayTransform::TrackedDeviceRelative {
                device_index,
                matrix,
            }))?;
        } else {
            apply(None)?;
        }
        *previous = index;
    }
    Ok(())
}

struct NativeOverlayDisplay<'a, N, R> {
    native: &'a mut NativeOverlay,
    overlay: &'a mut N,
    renderer: &'a mut R,
}

impl<N: NotificationSurface, R: OverlayRenderer> NativeDisplay for NativeOverlayDisplay<'_, N, R> {
    fn check(&mut self) -> Result<(), OverlayReason> {
        self.native.check(self.overlay)
    }

    fn anchor_ready(&self) -> bool {
        self.native.anchor_ready()
    }

    fn play_audio(&self, card: &NativeCard) -> bool {
        (self.native.play_audio)(&card.sound_path, card.volume)
    }

    fn show(&mut self, card: &NativeCard, alpha: f32) -> Result<(), OverlayReason> {
        let opacity = self.native.placement.opacity * alpha.clamp(0.001, 1.0);
        let frame = self.renderer.render_notification_with_avatar(
            &card.title,
            &card.content,
            card.avatar.as_deref().map(Vec::as_slice),
        );
        self.native.last_size = Some((frame.width(), frame.height()));
        self.overlay.present_card(opacity, &mut || frame.clone())
    }

    fn refresh(&mut self, card: &NativeCard) -> Result<bool, OverlayReason> {
        let frame = self.renderer.render_notification_with_avatar(
            &card.title,
            &card.content,
            card.avatar.as_deref().map(Vec::as_slice),
        );
        // A name that changes the card's size is only cached for the next notification.
        if self.native.last_size != Some((frame.width(), frame.height())) {
            return Ok(false);
        }
        self.overlay
            .present_card(self.native.placement.opacity, &mut || frame.clone())
            .map(|()| true)
    }

    fn fade(&mut self, alpha: f32) -> Result<(), OverlayReason> {
        self.overlay
            .set_alpha(self.native.placement.opacity * alpha)
            .map_err(|_| OverlayReason::NativeDisplayFailed)
    }

    fn hide(&mut self) -> Result<(), OverlayReason> {
        self.overlay.hide_overlay()
    }
}

fn step_native(
    queue: &NativeQueue,
    native: &mut impl NativeDisplay,
    shown_id: &mut Option<u64>,
) -> Result<Option<Duration>, OverlayReason> {
    if let Some(id) = *shown_id {
        match queue.poll_active(id, native.anchor_ready()) {
            ActivePoll::Fade {
                alpha,
                next_frame_in,
            } => {
                native.fade(alpha)?;
                return Ok(Some(next_frame_in));
            }
            ActivePoll::Refresh {
                card,
                next_frame_in,
            } => {
                let sent = native.refresh(&card)?;
                queue.finish_refresh(id, sent);
                card.trace(if sent {
                    "refresh"
                } else {
                    "refresh-skipped-size"
                });
                return Ok(Some(next_frame_in));
            }
            ActivePoll::Invalidated | ActivePoll::Expired => {
                *shown_id = None;
                native.hide()?;
            }
        }
    }
    loop {
        match queue.next_action(native.anchor_ready()) {
            NextAction::Empty => return Ok(None),
            NextAction::AudioOnly {
                mut note,
                no_overlay_on_failure,
            } => {
                let card = NativeCard::from(&note);
                let outcome = if native.play_audio(&card) {
                    Outcome::Sent
                } else if no_overlay_on_failure {
                    Outcome::DropNoOverlay
                } else {
                    Outcome::DropSendFailed
                };
                note.finish(outcome);
            }
            NextAction::Show {
                id,
                card,
                alpha,
                next_frame_in,
            } => match native.show(&card, alpha) {
                Ok(()) => {
                    card.trace("initial");
                    let _ = native.play_audio(&card);
                    queue.finish_active(id, Outcome::Sent, card.profile_applied);
                    *shown_id = Some(id);
                    return Ok(Some(next_frame_in));
                }
                Err(reason) => {
                    queue.fail_active(id, Outcome::DropSendFailed);
                    return Err(reason);
                }
            },
        }
    }
}

#[cfg(test)]
async fn run_native(
    native: &mut impl NativeDisplay,
    queue: &NativeQueue,
    stopping: &mut oneshot::Receiver<()>,
) -> Option<OverlayReason> {
    let mut tick = time::interval_at(Instant::now() + CHECK_INTERVAL, CHECK_INTERVAL);
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut dashboard_tick = time::interval_at(
        Instant::now() + DASHBOARD_POLL_INTERVAL,
        DASHBOARD_POLL_INTERVAL,
    );
    dashboard_tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut shown_id = None;
    let mut next_frame = match step_native(queue, native, &mut shown_id) {
        Ok(wait) => wait.map(|delay| Instant::now() + delay),
        Err(reason) => return Some(reason),
    };
    loop {
        let result = tokio::select! {
            biased;
            _ = &mut *stopping => return None,
            _ = tick.tick() => {
                native.check().and_then(|()| {
                    if let Some(id) = shown_id {
                        if queue.invalidate_active(id, native.anchor_ready()) {
                            shown_id = None;
                            next_frame = None;
                            native.hide()?;
                            next_frame = step_native(queue, native, &mut shown_id)?
                                .map(|delay| Instant::now() + delay);
                        }
                    }
                    Ok(())
                })
            }
            _ = dashboard_tick.tick(), if native.dashboard_active() => {
                native.check()
            }
            _ = async {
                time::sleep_until(next_frame.expect("scheduled frame")).await;
            }, if next_frame.is_some() => {
                step_native(queue, native, &mut shown_id).map(|wait| {
                    next_frame = wait.map(|delay| Instant::now() + delay);
                })
            }
            _ = queue.notified(), if shown_id.is_none() => {
                step_native(queue, native, &mut shown_id).map(|wait| {
                    next_frame = wait.map(|delay| Instant::now() + delay);
                })
            }
        };
        if let Err(reason) = result {
            return Some(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_dashboard_responses_do_not_clear_newer_input_or_waiting() {
        let mut page = settings_page::SettingsPage::from_config(&Config::default());
        let base = page.values.clone();
        page.values.overlay_x = 0.7;
        page.pending_request = Some(2);
        let mut waiting = Some(std::time::Instant::now());
        let mut regions = overlay_render::dashboard_hit_regions(&page);
        let snapshot = |response_id: Option<u64>, revision, x| {
            let mut values = base.clone();
            values.overlay_x = x;
            settings_page::SettingsSnapshot {
                values,
                revision,
                recovery_status: page.recovery_status,
                warning: None,
                error: None,
                command_response: response_id.is_some(),
                response_id,
            }
        };
        let old = snapshot(Some(1), 1, 0.3);
        let saved = snapshot(Some(2), 2, 0.7);
        let desktop = snapshot(None, 3, 0.9);
        apply_dashboard_snapshot(&mut page, &mut regions, &mut waiting, old);
        assert_eq!(page.values.overlay_x, 0.7);
        assert_eq!(page.pending_request, Some(2));
        assert!(waiting.is_some());
        // A newer desktop save can arrive before the matching VR response.
        apply_dashboard_snapshot(&mut page, &mut regions, &mut waiting, desktop);
        assert_eq!(page.pending_request, Some(2));
        assert_eq!(page.values.overlay_x, 0.7);
        apply_dashboard_snapshot(&mut page, &mut regions, &mut waiting, saved);
        assert_eq!(page.values.overlay_x, 0.9);
        assert_eq!(page.saved_revision(), 3);
        assert!(waiting.is_none());
        assert!(!page.is_dirty());
    }

    #[test]
    fn desktop_snapshot_preserves_explicit_return_to_base_while_vr_save_is_pending() {
        let mut page = settings_page::SettingsPage::from_config(&Config::default());
        page.pending_request = Some(2);
        page.pending_edits.overlay_x = Some(page.values.overlay_x);
        let expected = page.values.overlay_x;
        let mut values = page.values.clone();
        values.overlay_x = 0.3;
        let snapshot = settings_page::SettingsSnapshot {
            values,
            revision: 1,
            recovery_status: page.recovery_status,
            warning: None,
            error: None,
            command_response: false,
            response_id: None,
        };
        let mut waiting = Some(std::time::Instant::now());
        let mut regions = overlay_render::dashboard_hit_regions(&page);
        apply_dashboard_snapshot(&mut page, &mut regions, &mut waiting, snapshot);
        assert_eq!(page.values.overlay_x, expected);
        assert_eq!(page.pending_edits.overlay_x, Some(expected));
        assert_eq!(page.pending_request, Some(2));
        assert!(waiting.is_some());
    }

    #[test]
    fn dashboard_retry_is_bounded_and_leaves_notifications_independent() {
        let now = std::time::Instant::now();
        let mut due = now;
        let mut dashboard = None;
        let mut attempts = 0;
        retry_dashboard(&mut dashboard, &mut due, now, || {
            attempts += 1;
            Err(OverlayError::Call("key in use", 17))
        });
        retry_dashboard(&mut dashboard, &mut due, now, || {
            attempts += 1;
            Ok(())
        });
        assert_eq!(attempts, 1);
        retry_dashboard(&mut dashboard, &mut due, now + RETRY_DELAY, || {
            attempts += 1;
            Ok(())
        });
        assert_eq!(attempts, 2);
        assert!(dashboard.is_some());
    }

    #[test]
    fn inactive_thumbnail_failure_retries_only_after_backoff() {
        use std::cell::Cell;
        struct Fake(Cell<usize>);
        impl DashboardEventSource for Fake {
            fn poll_dashboard_events(&mut self, _: impl FnMut(super::super::DashboardEvent)) {}
        }
        impl DashboardSurface for Fake {
            fn is_active(&self) -> bool {
                false
            }
            fn upload_panel(&self, _: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                panic!("inactive panel rendered")
            }
            fn upload_thumbnail(&self, _: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                self.0.set(self.0.get() + 1);
                if self.0.get() == 1 {
                    Err(OverlayError::Call("fake", 1))
                } else {
                    Ok(())
                }
            }
        }
        let mut dashboard = Fake(Cell::new(0));
        let mut page = settings_page::SettingsPage::from_config(&Config::default());
        let mut input = settings_page::DashboardInput::default();
        let mut regions = overlay_render::dashboard_hit_regions(&page);
        let (commands, _commands_rx) = mpsc::unbounded_channel();
        let (_views_tx, mut views) = mpsc::unbounded_channel();
        let mut waiting = None;
        let mut last = None;
        let mut uploaded = false;
        let mut timing = DashboardUploadTiming::default();
        macro_rules! step {
            () => {
                step_dashboard_with(
                    &mut dashboard,
                    &mut page,
                    &mut input,
                    &mut regions,
                    &commands,
                    &mut views,
                    &mut waiting,
                    &mut last,
                    &mut uploaded,
                    &mut timing,
                    &mut (),
                    |_, _, _| panic!("inactive panel rendered"),
                    |_| overlay_render::RgbaFrame::test_frame(0),
                )
            };
        }
        step!();
        assert!(!uploaded);
        assert!(timing.thumbnail_retry.is_some());
        step!();
        assert_eq!(dashboard.0.get(), 1);
        timing.thumbnail_retry = Some(std::time::Instant::now() - Duration::from_millis(1));
        step!();
        assert!(uploaded);
        assert_eq!(dashboard.0.get(), 2);
    }

    #[derive(Default)]
    struct FakePlacementTarget {
        width: Option<f32>,
        transform: Option<OverlayTransform>,
    }
    impl PlacementTarget for FakePlacementTarget {
        fn width(&mut self, width: f32) -> Result<(), OverlayReason> {
            self.width = Some(width);
            Ok(())
        }
        fn transform(&mut self, transform: OverlayTransform) -> Result<(), OverlayReason> {
            self.transform = Some(transform);
            Ok(())
        }
        fn controllers(&self) -> (Option<u32>, Option<u32>) {
            (Some(4), Some(5))
        }
        fn hide_placement(&mut self) -> Result<(), OverlayReason> {
            Ok(())
        }
    }

    #[test]
    fn live_placement_updates_existing_target_and_controller_transform() {
        let mut target = FakePlacementTarget::default();
        let mut state = LivePlacement::from_config(&Config::default()).unwrap();
        let mut next = Config {
            overlay_width_m: 0.8,
            overlay_x: 0.25,
            overlay_opacity: 0.6,
            ..Config::default()
        };
        state.apply(&next, &mut target).unwrap();
        assert_eq!(target.width, Some(0.8));
        assert_eq!(state.opacity, 0.6);
        match target.transform.unwrap() {
            OverlayTransform::TrackedDeviceRelative { matrix, .. } => {
                assert_eq!(matrix[0][3], 0.25)
            }
            _ => panic!("expected HMD-relative transform"),
        }
        next.overlay_anchor = OverlayAnchor::Left;
        state.apply(&next, &mut target).unwrap();
        assert!(matches!(
            target.transform,
            Some(OverlayTransform::TrackedDeviceRelative {
                device_index: 4,
                ..
            })
        ));
    }
    use std::sync::atomic::AtomicUsize;

    fn test_frame_for_page(page: &settings_page::SettingsPage) -> overlay_render::RgbaFrame {
        let mut tag = (page.focused() as u8).wrapping_mul(17);
        tag ^= (page.active_tab() as u8).wrapping_mul(53);
        tag ^= u8::from(page.last_warning.is_some()).wrapping_mul(7);
        tag ^= u8::from(page.last_error.is_some()).wrapping_mul(11);
        tag ^= (page.values.notification_timeout.to_bits() & 0xff) as u8;
        tag ^= (page.values.overlay_x.to_bits() & 0xff) as u8;
        overlay_render::RgbaFrame::test_frame(tag)
    }

    #[test]
    fn dashboard_coalesces_moves_uploads_focus_immediately_and_backs_off_failures() {
        use std::{cell::Cell, collections::VecDeque};
        struct Surface {
            events: VecDeque<super::super::DashboardEvent>,
            uploads: Cell<usize>,
            fail: Cell<bool>,
        }
        impl DashboardEventSource for Surface {
            fn poll_dashboard_events(&mut self, mut f: impl FnMut(super::super::DashboardEvent)) {
                while let Some(event) = self.events.pop_front() {
                    f(event);
                }
            }
        }
        impl DashboardSurface for Surface {
            fn is_active(&self) -> bool {
                true
            }
            fn upload_panel(&self, _: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                self.uploads.set(self.uploads.get() + 1);
                if self.fail.get() {
                    Err(OverlayError::InvalidInput("test"))
                } else {
                    Ok(())
                }
            }
            fn upload_thumbnail(&self, _: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                Ok(())
            }
        }
        let mut surface = Surface {
            events: VecDeque::new(),
            uploads: Cell::new(0),
            fail: Cell::new(false),
        };
        let mut page = settings_page::SettingsPage::from_config(&Config::default());
        let mut regions = overlay_render::dashboard_hit_regions(&page);
        let mut input = settings_page::DashboardInput::default();
        let (tx, _) = mpsc::unbounded_channel();
        let (_, mut rx) = mpsc::unbounded_channel();
        let mut waiting = None;
        let mut last = None;
        let mut thumbnail = false;
        let mut timing = DashboardUploadTiming::default();
        let mut run = |surface: &mut Surface,
                       page: &mut settings_page::SettingsPage,
                       timing: &mut DashboardUploadTiming| {
            step_dashboard_with(
                surface,
                page,
                &mut input,
                &mut regions,
                &tx,
                &mut rx,
                &mut waiting,
                &mut last,
                &mut thumbnail,
                timing,
                &mut (),
                |_, page, _| test_frame_for_page(page),
                |_| overlay_render::RgbaFrame::test_frame(0),
            );
        };
        run(&mut surface, &mut page, &mut timing);
        assert_eq!(surface.uploads.get(), 1);
        let center_of = |item: settings_page::SettingId| {
            let region = overlay_render::dashboard_hit_regions(&page)
                .into_iter()
                .find(|r| r.item == item)
                .unwrap()
                .rect;
            [
                region.x + region.width / 2.0,
                region.y + region.height / 2.0,
            ]
        };
        let timeout_point = center_of(settings_page::SettingId::NotificationTimeout);
        let volume_point = center_of(settings_page::SettingId::NotificationVolume);

        // Consecutive Move events coalesce in one tick, and focus uploads immediately without 150ms throttling.
        surface
            .events
            .push_back(super::super::DashboardEvent::Move {
                position: volume_point,
                cursor: 0,
            });
        surface
            .events
            .push_back(super::super::DashboardEvent::Move {
                position: timeout_point,
                cursor: 0,
            });
        run(&mut surface, &mut page, &mut timing);
        assert_eq!(
            page.focused(),
            settings_page::SettingId::NotificationTimeout
        );
        assert_eq!(surface.uploads.get(), 2);
        assert!(timing.pending_focus_change.is_none());

        // Another immediate focus change uploads on the very next tick, and failure triggers 1s backoff.
        surface
            .events
            .push_back(super::super::DashboardEvent::Move {
                position: volume_point,
                cursor: 0,
            });
        surface.fail.set(true);
        run(&mut surface, &mut page, &mut timing);
        assert_eq!(page.focused(), settings_page::SettingId::NotificationVolume);
        assert_eq!(surface.uploads.get(), 3);
        assert!(timing.panel_retry.is_some());
        assert_eq!(
            timing.pending_focus_change.map(|p| (p.from, p.to)),
            Some((
                settings_page::SettingId::NotificationTimeout,
                settings_page::SettingId::NotificationVolume,
            ))
        );

        // Backoff prevents immediate retry even after failure clears.
        surface.fail.set(false);
        run(&mut surface, &mut page, &mut timing);
        assert_eq!(surface.uploads.get(), 3);

        // Once the 1s retry deadline expires, upload succeeds and clears pending latency tracking.
        timing.panel_retry = Some(std::time::Instant::now() - Duration::from_millis(1));
        run(&mut surface, &mut page, &mut timing);
        run(&mut surface, &mut page, &mut timing);
        assert_eq!(surface.uploads.get(), 4);
        assert!(timing.pending_focus_change.is_none());
    }

    #[test]
    fn dashboard_skips_panel_upload_when_rendered_frame_hash_is_unchanged() {
        use std::{cell::Cell, collections::VecDeque};
        struct Surface {
            events: VecDeque<super::super::DashboardEvent>,
            uploads: Cell<usize>,
        }
        impl DashboardEventSource for Surface {
            fn poll_dashboard_events(&mut self, mut f: impl FnMut(super::super::DashboardEvent)) {
                while let Some(event) = self.events.pop_front() {
                    f(event);
                }
            }
        }
        impl DashboardSurface for Surface {
            fn is_active(&self) -> bool {
                true
            }
            fn upload_panel(&self, _: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                self.uploads.set(self.uploads.get() + 1);
                Ok(())
            }
            fn upload_thumbnail(&self, _: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                Ok(())
            }
        }
        let mut surface = Surface {
            events: VecDeque::new(),
            uploads: Cell::new(0),
        };
        let mut page = settings_page::SettingsPage::from_config(&Config::default());
        let mut regions = overlay_render::dashboard_hit_regions(&page);
        let mut input = settings_page::DashboardInput::default();
        let (tx, _) = mpsc::unbounded_channel();
        let (_, mut rx) = mpsc::unbounded_channel();
        let mut waiting = None;
        let mut last = None;
        let mut thumbnail = false;
        let mut timing = DashboardUploadTiming::default();

        let mut run = |surface: &mut Surface,
                       page: &mut settings_page::SettingsPage,
                       last: &mut Option<settings_page::SettingsPage>,
                       timing: &mut DashboardUploadTiming| {
            step_dashboard_with(
                surface,
                page,
                &mut input,
                &mut regions,
                &tx,
                &mut rx,
                &mut waiting,
                last,
                &mut thumbnail,
                timing,
                &mut (),
                |_, _, _| overlay_render::RgbaFrame::test_frame(42),
                |_| overlay_render::RgbaFrame::test_frame(0),
            );
        };
        run(&mut surface, &mut page, &mut last, &mut timing);
        assert_eq!(surface.uploads.get(), 1);

        let region = overlay_render::dashboard_hit_regions(&page)
            .into_iter()
            .find(|r| r.item == settings_page::SettingId::NotificationTimeout)
            .unwrap()
            .rect;
        surface
            .events
            .push_back(super::super::DashboardEvent::Move {
                position: [
                    region.x + region.width / 2.0,
                    region.y + region.height / 2.0,
                ],
                cursor: 0,
            });
        run(&mut surface, &mut page, &mut last, &mut timing);
        assert_eq!(
            page.focused(),
            settings_page::SettingId::NotificationTimeout
        );
        assert_eq!(
            surface.uploads.get(),
            1,
            "identical pixel content hash must skip redundant SetOverlayRaw upload"
        );
        assert_eq!(last.as_ref(), Some(&page));
        assert!(timing.pending_focus_change.is_none());

        // Reopening via Shown clears last_panel_hash so the texture is refreshed.
        surface
            .events
            .push_back(super::super::DashboardEvent::Shown);
        run(&mut surface, &mut page, &mut last, &mut timing);
        assert_eq!(surface.uploads.get(), 2);
    }

    #[test]
    fn focus_upload_latency_trace_formats_milliseconds_and_microseconds() {
        let line = format_focus_upload_latency(
            settings_page::SettingId::OverlayMode,
            settings_page::SettingId::NotificationTimeout,
            Duration::from_micros(3_456),
        );
        assert_eq!(
            line,
            "focus_upload_latency from=OverlayMode to=NotificationTimeout delay_ms=3.456 delay_us=3456"
        );
    }

    struct FakeNative {
        delivered: mpsc::UnboundedSender<(OverlayRoute, String)>,
        dropped: Arc<AtomicUsize>,
        fail_display: Arc<AtomicBool>,
        steamvr_running: Arc<AtomicBool>,
    }

    impl Drop for FakeNative {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl NativeDisplay for FakeNative {
        fn check(&mut self) -> Result<(), OverlayReason> {
            if self.steamvr_running.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(OverlayReason::NativeDisconnected)
            }
        }

        fn show(&mut self, card: &NativeCard, _alpha: f32) -> Result<(), OverlayReason> {
            self.delivered
                .send((OverlayRoute::Native, card.title.clone()))
                .unwrap();
            if self.fail_display.load(Ordering::SeqCst) {
                return Err(OverlayReason::NativeDisplayFailed);
            }
            Ok(())
        }

        fn hide(&mut self) -> Result<(), OverlayReason> {
            Ok(())
        }
    }

    async fn send(sender: &XsOverlaySender, title: &str) -> bool {
        sender
            .send_notification(title, "test", None, "", 0.0, 1.0)
            .await
    }

    #[test]
    fn controller_changes_apply_transform_hide_and_retry_failures() {
        let matrix = [[1.0; 4]; 3];
        let transform = OverlayTransform::TrackedDeviceRelative {
            device_index: 0,
            matrix,
        };
        let mut current = None;
        let mut calls = Vec::new();
        for next in [None, Some(3), Some(3), Some(7), None] {
            refresh_controller_index(&mut current, next, transform, |action| {
                calls.push(action);
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(
            calls,
            [
                Some(OverlayTransform::TrackedDeviceRelative {
                    device_index: 3,
                    matrix
                }),
                Some(OverlayTransform::TrackedDeviceRelative {
                    device_index: 7,
                    matrix
                }),
                None
            ]
        );
        assert_eq!(current, None);
        assert_eq!(
            refresh_controller_index(&mut current, Some(9), transform, |_| Err(
                OverlayReason::NativeDisplayFailed
            )),
            Err(OverlayReason::NativeDisplayFailed)
        );
        assert_eq!(current, None);
        refresh_controller_index(&mut current, Some(9), transform, |_| Ok(())).unwrap();
        assert_eq!(current, Some(9));
    }

    #[tokio::test(start_paused = true)]
    async fn auto_holds_fallback_recovers_and_never_replays_an_uncertain_delivery() {
        let mode = OverlayMode::Auto;
        let (sender, routing, routes) = Routes::new(mode, Client::new(), Arc::default());
        let (stop, stopping) = oneshot::channel();
        let (delivered, mut messages) = mpsc::unbounded_channel();
        let (xs_started, mut starts) = mpsc::unbounded_channel();
        let (attempts, dropped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let fail_display = Arc::new(AtomicBool::new(false));
        let steamvr_running = Arc::new(AtomicBool::new(true));
        let connect = {
            let steamvr_running = steamvr_running.clone();
            let (attempts, delivered, dropped, fail_display) = (
                attempts.clone(),
                delivered.clone(),
                dropped.clone(),
                fail_display.clone(),
            );
            move || match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => Err(OverlayReason::SteamVrUnavailable),
                1 => Err(OverlayReason::DllMissing),
                _ => Ok(FakeNative {
                    delivered: delivered.clone(),
                    dropped: dropped.clone(),
                    fail_display: fail_display.clone(),
                    steamvr_running: steamvr_running.clone(),
                }),
            }
        };
        let run_xs = move |mut rx: mpsc::Receiver<QueuedNotification>,
                           connected: Arc<AtomicBool>,
                           _: XsOverlaySender| {
            let delivered = delivered.clone();
            let xs_started = xs_started.clone();
            async move {
                let _guard = super::super::ConnectionGuard(connected.clone());
                connected.store(true, Ordering::SeqCst);
                xs_started.send(connected).unwrap();
                while let Some(note) = rx.recv().await {
                    delivered
                        .send((OverlayRoute::Xsoverlay, note.title.clone()))
                        .unwrap();
                }
            }
        };
        let task = tokio::spawn(routes.run_native_modes(mode, stopping, connect, run_xs));
        let mut changes = routing.clone();
        let first_xs = starts.recv().await.unwrap();
        assert_eq!(routing.status().reason, OverlayReason::SteamVrUnavailable);
        assert!(send(&sender, "fallback").await);
        assert_eq!(
            messages.recv().await.unwrap(),
            (OverlayRoute::Xsoverlay, "fallback".into())
        );
        time::advance(RETRY_DELAY - Duration::from_secs(1)).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        time::advance(Duration::from_secs(1)).await;
        changes
            .0
            .wait_for(|state| state.reason == OverlayReason::DllMissing)
            .await
            .unwrap();
        assert!(routing.with_xsoverlay_selected(&first_xs, || true));
        assert!(starts.try_recv().is_err());
        time::advance(RETRY_DELAY).await;
        changes
            .0
            .wait_for(|state| state.route() == Some(OverlayRoute::Native))
            .await
            .unwrap();
        assert!(!first_xs.load(Ordering::SeqCst));
        assert!(
            !routing.with_xsoverlay_selected(&first_xs, || panic!("inactive recovery admitted"))
        );
        fail_display.store(true, Ordering::SeqCst);
        assert!(send(&sender, "uncertain delivery").await);
        assert_eq!(
            messages.recv().await.unwrap(),
            (OverlayRoute::Native, "uncertain delivery".into())
        );
        let second_xs = starts.recv().await.unwrap();
        assert_eq!(routing.status().reason, OverlayReason::NativeDisplayFailed);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(!routing.with_xsoverlay_selected(&first_xs, || panic!("stale recovery admitted")));
        assert!(send(&sender, "next notification").await);
        assert_eq!(
            messages.recv().await.unwrap(),
            (OverlayRoute::Xsoverlay, "next notification".into())
        );
        assert!(messages.try_recv().is_err());
        fail_display.store(false, Ordering::SeqCst);
        time::advance(RETRY_DELAY).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(routing.with_xsoverlay_selected(&second_xs, || true));
        time::advance(DISPLAY_RETRY_DELAY - RETRY_DELAY).await;
        changes
            .0
            .wait_for(|state| state.route() == Some(OverlayRoute::Native))
            .await
            .unwrap();
        assert!(!second_xs.load(Ordering::SeqCst));
        assert!(send(&sender, "native again").await);
        assert_eq!(
            messages.recv().await.unwrap(),
            (OverlayRoute::Native, "native again".into())
        );
        steamvr_running.store(false, Ordering::SeqCst);
        time::advance(CHECK_INTERVAL).await;
        let third_xs = starts.recv().await.unwrap();
        assert_eq!(routing.status().reason, OverlayReason::NativeDisconnected);
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
        steamvr_running.store(true, Ordering::SeqCst);
        time::advance(RETRY_DELAY).await;
        changes
            .0
            .wait_for(|state| state.route() == Some(OverlayRoute::Native))
            .await
            .unwrap();
        assert!(!third_xs.load(Ordering::SeqCst));
        stop.send(()).unwrap();
        task.await.unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), 3);
        assert_eq!(
            routing.status(),
            OverlayStatus::inactive(OverlayReason::Stopped)
        );
        assert!(!send(&sender, "old sender").await);
    }

    #[test]
    fn new_overlay_clears_previous_dashboard_wait() {
        let waiting = Mutex::new(Some(std::time::Instant::now()));
        clear_dashboard_waiting(&waiting);
        assert!(waiting.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn starting_disabled_overlay_clears_previous_dashboard_wait() {
        let config = Config {
            overlay_mode: OverlayMode::Disabled,
            ..Config::default()
        };
        let waiting = Arc::new(Mutex::new(Some(std::time::Instant::now())));
        let (commands, _command_rx) = mpsc::unbounded_channel();
        let (_view_tx, views) = mpsc::unbounded_channel();
        let (_sender, service) = OverlayService::start_with_audio(
            config,
            Client::new(),
            Arc::default(),
            |_, _| false,
            false,
            commands,
            views,
            Arc::clone(&waiting),
        );
        assert!(waiting.lock().unwrap().is_none());
        service.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn stop_times_out_without_waiting_for_the_worker() {
        let (_, routing, _) = Routes::new(OverlayMode::Native, Client::new(), Arc::default());
        let (stop, mut stopping) = oneshot::channel();
        let (done, finished) = oneshot::channel();
        let (placement, _) = watch::channel(settings_page::SettingsValues::default());
        let service = OverlayService {
            routing,
            placement,
            stop,
            finished,
        };
        let started = Instant::now();
        assert!(!service.stop().await);
        assert_eq!(started.elapsed(), STOP_TIMEOUT);
        assert_eq!(stopping.try_recv(), Ok(()));
        assert!(done.send(()).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn native_delivers_sound_only_without_showing_a_card_and_preserves_normal_body() {
        struct Display(mpsc::UnboundedSender<String>);
        impl NativeDisplay for Display {
            fn check(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
            fn show(&mut self, card: &NativeCard, _alpha: f32) -> Result<(), OverlayReason> {
                self.0.send(format!("card: {}", card.content)).unwrap();
                Ok(())
            }
            fn hide(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
            fn play_audio(&self, card: &NativeCard) -> bool {
                self.0.send(format!("audio: {}", card.sound_path)).unwrap();
                true
            }
        }
        let mode = OverlayMode::Native;
        let sound_only = Arc::new(AtomicBool::new(true));
        let (sender, mut routing, routes) = Routes::new(mode, Client::new(), sound_only.clone());
        let (stop, stopping) = oneshot::channel();
        let (events, mut played) = mpsc::unbounded_channel();
        let task = tokio::spawn(routes.run_native_modes(
            mode,
            stopping,
            move || Ok(Display(events.clone())),
            |_, _, _| async { panic!("explicit native selected XSOverlay") },
        ));
        routing
            .0
            .wait_for(|state| state.reason == OverlayReason::NativeReady)
            .await
            .unwrap();
        assert!(
            sender
                .send_notification("title", "private body", None, "default", 0.5, 5.0)
                .await
        );
        assert_eq!(played.recv().await.as_deref(), Some("audio: default"));
        sound_only.store(false, Ordering::SeqCst);
        assert!(
            sender
                .send_notification("title", "normal body", None, "default", 0.5, 5.0)
                .await
        );
        assert_eq!(played.recv().await.as_deref(), Some("card: normal body"));
        assert_eq!(played.recv().await.as_deref(), Some("audio: default"));
        stop.send(()).unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn routed_recovery_discards_a_restart_delivered_after_its_route_ends() {
        use super::super::supervisor::{self, RecoveryPolicy, RecoveryState, RecoveryStatus};
        use crate::system::VrProcessSnapshot;

        struct Probe(Arc<AtomicBool>);
        impl supervisor::ProcessProbe for Probe {
            fn snapshot(&self) -> Option<VrProcessSnapshot> {
                Some(VrProcessSnapshot {
                    steamvr: true,
                    xsoverlay: self.0.load(Ordering::SeqCst),
                })
            }
        }
        struct Launcher(mpsc::UnboundedSender<()>);
        impl supervisor::XsOverlayLauncher for Launcher {
            fn launch(&self) -> std::io::Result<()> {
                self.0.send(()).unwrap();
                Ok(())
            }
        }
        let (_, routing, mut routes) =
            Routes::new(OverlayMode::Auto, Client::new(), Arc::default());
        let (pause_tx, pause) = watch::channel(false);
        let (restart, requests) = mpsc::channel(2);
        let policy = RecoveryPolicy {
            generation: 0,
            enabled: true,
            only_while_steamvr: true,
            restart_delay: Duration::from_secs(120),
            max_restarts: 1,
        };
        let (config_tx, config) = watch::channel(policy);
        let (status, mut statuses) = watch::channel(RecoveryStatus {
            state: RecoveryState::Disabled,
            restarts: 0,
            next_attempt_in: None,
        });
        let present = Arc::new(AtomicBool::new(true));
        let (launched, mut launches) = mpsc::unbounded_channel();
        let recovery = tokio::spawn(supervisor::run_routed(
            config,
            pause,
            requests,
            status,
            Probe(present.clone()),
            Launcher(launched),
            Some(routing.clone()),
        ));
        let mock_xs = |_, _, _| std::future::pending::<()>();
        routes.start_xsoverlay(OverlayReason::SteamVrUnavailable, mock_xs);
        time::timeout(
            Duration::from_secs(5),
            statuses.wait_for(|s| s.state == RecoveryState::Watching),
        )
        .await
        .unwrap()
        .unwrap();
        let stale =
            supervisor::RestartRequest::capture(pause_tx.subscribe(), Some(&routing)).unwrap();
        routes.clear_xsoverlay(OverlayReason::ProbingNative).await;
        time::timeout(
            Duration::from_secs(5),
            statuses.wait_for(|s| s.state == RecoveryState::Disabled),
        )
        .await
        .unwrap()
        .unwrap();
        present.store(false, Ordering::SeqCst);
        restart.send(stale).await.unwrap();
        routes.start_xsoverlay(OverlayReason::NativeDisconnected, mock_xs);
        let permit = time::timeout(Duration::from_secs(5), restart.reserve_many(2))
            .await
            .unwrap()
            .unwrap();
        drop(permit);
        assert!(launches.try_recv().is_err());
        assert_eq!(statuses.borrow().restarts, 0);
        let current =
            supervisor::RestartRequest::capture(pause_tx.subscribe(), Some(&routing)).unwrap();
        restart.send(current).await.unwrap();
        time::timeout(Duration::from_secs(5), launches.recv())
            .await
            .unwrap()
            .unwrap();
        drop(config_tx);
        recovery.await.unwrap();
        routes.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn native_mode_never_activates_xsoverlay_and_disabled_rejects_notifications() {
        let mode = OverlayMode::Native;
        let (sender, mut routing, routes) = Routes::new(mode, Client::new(), Arc::default());
        let (stop, stopping) = oneshot::channel();
        let task = tokio::spawn(routes.run_native_modes::<FakeNative, _>(
            mode,
            stopping,
            || Err(OverlayReason::NativeInitializationFailed),
            |_, _, _| async { panic!("explicit native requested an XSOverlay task") },
        ));
        routing
            .0
            .wait_for(|state| state.reason == OverlayReason::NativeInitializationFailed)
            .await
            .unwrap();
        assert!(!send(&sender, "no fallback").await);
        stop.send(()).unwrap();
        task.await.unwrap();

        let config = Config {
            overlay_mode: OverlayMode::Disabled,
            ..Config::default()
        };
        let (sender, service) = OverlayService::start(config, Client::new(), Arc::default());
        assert_eq!(
            service.routing.status(),
            OverlayStatus::inactive(OverlayReason::Disabled)
        );
        assert!(!send(&sender, "disabled").await);
        service.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn native_bursts_bound_live_notifications_over_a_simulated_day() {
        const MINUTES: usize = 24 * 60;
        // Keep the expected limit independent of the queue's capacity constant (1 active + 7 waiting).
        const EXPECTED_MAX_LIVE: usize = 8;
        let mode = OverlayMode::Native;
        let payload_marker = Arc::new(AtomicBool::new(false));
        let (sender, mut routing, routes) =
            Routes::new(mode, Client::new(), payload_marker.clone());
        let baseline = Arc::strong_count(&payload_marker);
        let (stop, stopping) = oneshot::channel();
        let (delivered, mut messages) = mpsc::unbounded_channel();
        let task = tokio::spawn(routes.run_native_modes(
            mode,
            stopping,
            move || {
                Ok(FakeNative {
                    delivered: delivered.clone(),
                    dropped: Arc::default(),
                    fail_display: Arc::default(),
                    steamvr_running: Arc::new(AtomicBool::new(true)),
                })
            },
            |_, _, _| async { panic!("explicit native requested an XSOverlay task") },
        ));
        routing
            .0
            .wait_for(|state| state.reason == OverlayReason::NativeReady)
            .await
            .unwrap();

        let content = "test ".repeat(512);
        for minute in 0..MINUTES {
            let title = format!("active {minute}");
            assert!(
                sender
                    .send_notification(&title, &content, None, "", 0.0, 30.0)
                    .await
            );
            assert_eq!(
                messages.recv().await.unwrap(),
                (OverlayRoute::Native, title.clone())
            );
            assert_eq!(Arc::strong_count(&payload_marker), baseline + 1);
            assert!(
                !sender
                    .send_notification(&title, &content, None, "", 0.0, 30.0)
                    .await
            );

            for index in 0..3 * EXPECTED_MAX_LIVE {
                let accepted = sender
                    .send_notification(&format!("waiting {index}"), &content, None, "", 0.0, 1.0)
                    .await;
                assert!(accepted);
                assert!(Arc::strong_count(&payload_marker) <= baseline + EXPECTED_MAX_LIVE);
            }
            assert_eq!(
                Arc::strong_count(&payload_marker),
                baseline + EXPECTED_MAX_LIVE
            );

            // The active card outlives the waiting items' TTL. All must be
            // released by the next burst, and none may reach the display.
            time::sleep(Duration::from_secs(60)).await;
            assert!(matches!(
                messages.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            assert_eq!(Arc::strong_count(&payload_marker), baseline);
        }

        stop.send(()).unwrap();
        task.await.unwrap();
        assert!(!send(&sender, "after stop").await);
    }

    #[tokio::test(start_paused = true)]
    async fn routed_native_queue_deduplicates_evicts_oldest_and_applies_both_fades() {
        struct Display(mpsc::UnboundedSender<(&'static str, f32, String)>);
        impl NativeDisplay for Display {
            fn check(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
            fn show(&mut self, card: &NativeCard, alpha: f32) -> Result<(), OverlayReason> {
                self.0.send(("show", alpha, card.title.clone())).unwrap();
                Ok(())
            }
            fn hide(&mut self) -> Result<(), OverlayReason> {
                self.0.send(("hide", 0.0, String::new())).unwrap();
                Ok(())
            }
            fn fade(&mut self, alpha: f32) -> Result<(), OverlayReason> {
                self.0.send(("fade", alpha, String::new())).unwrap();
                Ok(())
            }
        }
        let mode = OverlayMode::Native;
        let (sender, mut routing, routes) = Routes::new(mode, Client::new(), Arc::default());
        let (stop, stopping) = oneshot::channel();
        let (events, mut rendered) = mpsc::unbounded_channel();
        let task = tokio::spawn(routes.run_native_modes(
            mode,
            stopping,
            move || Ok(Display(events.clone())),
            |_, _, _| async { panic!("explicit native selected XSOverlay") },
        ));
        routing
            .0
            .wait_for(|state| state.reason == OverlayReason::NativeReady)
            .await
            .unwrap();
        assert!(send(&sender, "active").await);
        assert_eq!(
            rendered.recv().await.unwrap(),
            ("show", 0.0, "active".into())
        );
        assert!(!send(&sender, "active").await);
        for index in 0..9 {
            assert!(send(&sender, &index.to_string()).await);
        }
        assert!(!send(&sender, "8").await);
        time::advance(Duration::from_millis(100)).await;
        assert_eq!(rendered.recv().await.unwrap().1, 0.5);
        time::advance(Duration::from_millis(100)).await;
        assert_eq!(rendered.recv().await.unwrap().1, 1.0);
        time::advance(Duration::from_millis(600)).await;
        assert_eq!(rendered.recv().await.unwrap().1, 1.0);
        time::advance(Duration::from_millis(100)).await;
        assert_eq!(rendered.recv().await.unwrap().1, 0.5);
        time::advance(Duration::from_millis(100)).await;
        assert_eq!(rendered.recv().await.unwrap().0, "hide");
        // One slot is held by "active", so 7 waiting slots hold "2".."8".
        assert_eq!(rendered.recv().await.unwrap(), ("show", 0.0, "2".into()));
        stop.send(()).unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn default_route_sends_compatible_notification_and_audio_over_websocket() {
        let sound_file = crate::vr::tests::TestSound::new();
        use futures_util::StreamExt;
        use serde_json::{json, Value};
        use tokio_tungstenite::{accept_async, client_async, tungstenite::Message};

        let sound_only = Arc::new(AtomicBool::new(false));
        let mode = Config::default().overlay_mode;
        assert_eq!(mode, OverlayMode::Xsoverlay);
        let (client, server) = tokio::io::duplex(8192);
        let (sender, routing, mut routes) = Routes::new(mode, Client::new(), sound_only.clone());
        routes.start_xsoverlay(
            OverlayReason::ExplicitXsoverlay,
            |rx, connected, sender| async move {
                let mut client = Some(client);
                super::super::xsoverlay_loop_with(rx, connected, sender, || {
                    let client = client.take().expect("one connection");
                    async move {
                        client_async("ws://localhost/", client)
                            .await
                            .map(|(socket, _)| socket)
                    }
                })
                .await;
            },
        );
        let mut peer = accept_async(server).await.unwrap();
        let mut receive = async || loop {
            let packet = peer.next().await.unwrap().unwrap();
            let Message::Text(packet) = packet else {
                continue;
            };
            let packet: Value = serde_json::from_str(&packet).unwrap();
            let data: Value = serde_json::from_str(packet["jsonData"].as_str().unwrap()).unwrap();
            if data["title"] == "DiToVR" {
                continue;
            }
            assert_eq!(packet["sender"], "DiToVR");
            assert_eq!(packet["target"], "xsoverlay");
            return (packet["command"].clone(), data);
        };
        time::timeout(Duration::from_secs(5), async {
            while !routing.status().ready {
                tokio::task::yield_now().await;
            }
            assert_eq!(routing.status().reason, OverlayReason::ExplicitXsoverlay);
            assert!(
                sender
                    .send_notification("title", "body", None, "default", 0.6, 5.0)
                    .await
            );
            assert_eq!(
                receive().await,
                (
                    json!("SendNotification"),
                    json!({
                        "type": 1, "timeout": 5.0, "height": 175, "opacity": 1.0, "volume": 0.6,
                        "audioPath": "default", "title": "title", "content": "body",
                        "useBase64Icon": false, "icon": "default"
                    })
                )
            );
            sound_only.store(true, Ordering::SeqCst);
            assert!(
                sender
                    .send_notification("private", "private", None, sound_file.path(), 0.5, 5.0)
                    .await
            );
            assert_eq!(
                receive().await,
                (
                    json!("PlayAudio"),
                    json!({
                        "audioPath": reqwest::Url::from_file_path(sound_file.path()).unwrap().as_str(), "volume": 0.5, "spatial": false
                    })
                )
            );
        })
        .await
        .unwrap();
        routes.stop().await;
    }

    #[tokio::test]
    async fn avatar_refresh_waits_for_stable_visibility_and_happens_once() {
        #[derive(Default)]
        struct Display {
            shown: Vec<(f32, bool)>,
            titles: Vec<String>,
            hides: usize,
        }
        impl NativeDisplay for Display {
            fn check(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
            fn show(&mut self, card: &NativeCard, alpha: f32) -> Result<(), OverlayReason> {
                self.shown.push((alpha, card.avatar.is_some()));
                self.titles.push(card.title.clone());
                Ok(())
            }
            fn hide(&mut self) -> Result<(), OverlayReason> {
                self.hides += 1;
                Ok(())
            }
        }
        let base = std::time::Instant::now();
        let clock = Arc::new(Mutex::new(base));
        let shared: SharedClock = {
            let clock = Arc::clone(&clock);
            Arc::new(move || *clock.lock().unwrap())
        };
        let (sender, _routing, routes) = Routes::new_with_clock(
            OverlayMode::Native,
            Client::new(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&shared),
        );
        let queue = Arc::new(NativeQueue::with_clock(shared));
        routes.selection.send_replace(Selection {
            reason: OverlayReason::NativeReady,
            destination: Some(Destination::Native(Arc::clone(&queue))),
        });
        assert!(
            sender
                .send_notification("sender", "body", None, "", 0.0, 1.0)
                .await
        );
        let mut display = Display::default();
        let mut id = None;
        step_native(&queue, &mut display, &mut id).unwrap();
        let (tx, rx) = watch::channel(super::super::avatar::Status::Pending);
        queue
            .state
            .lock()
            .unwrap()
            .active_mut(id.unwrap())
            .unwrap()
            .avatar = Some(rx);
        tx.send(super::super::avatar::Status::Ready(
            super::super::avatar::Profile {
                bytes: Some(Arc::new(vec![1])),
                nickname: Some("server nick".into()),
                completed: std::time::Instant::now(),
                icon_source: "guild",
                fetch_ms: 1,
            },
        ))
        .unwrap();
        *clock.lock().unwrap() = base + Duration::from_millis(100);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.shown.len(), 1);
        *clock.lock().unwrap() = base + Duration::from_millis(250);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.shown, [(0.0, false), (1.0, true)]);
        assert_eq!(display.titles, ["sender", "server nick"]);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.shown.len(), 2);
        *clock.lock().unwrap() = base + Duration::from_secs(2);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.shown.len(), 2);
        assert_eq!(display.hides, 1);
        assert!(
            sender
                .send_notification("next", "body", None, "", 0.0, 1.0)
                .await
        );
        step_native(&queue, &mut display, &mut id).unwrap();
        let (late_tx, late_rx) = watch::channel(super::super::avatar::Status::Pending);
        let cached_rx = late_rx.clone();
        let deadline = {
            let mut state = queue.state.lock().unwrap();
            let note = state.active_mut(id.unwrap()).unwrap();
            note.avatar = Some(late_rx);
            note.avatar_deadline.unwrap()
        };
        late_tx
            .send(super::super::avatar::Status::Ready(
                super::super::avatar::Profile {
                    bytes: Some(Arc::new(vec![2])),
                    nickname: Some("late nick".into()),
                    completed: deadline + Duration::from_millis(1),
                    icon_source: "global",
                    fetch_ms: 801,
                },
            ))
            .unwrap();
        *clock.lock().unwrap() = base + Duration::from_millis(2250);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.titles.last().unwrap(), "next");
        assert_eq!(display.shown.len(), 3);
        *clock.lock().unwrap() = base + Duration::from_secs(4);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert!(
            sender
                .send_notification("third", "body", None, "", 0.0, 1.0)
                .await
        );
        {
            let mut state = queue.state.lock().unwrap();
            let active_id = state
                .sample_next(FADE_FRAME, native_display_duration)
                .unwrap()
                .id;
            let note = state.active_mut(active_id).unwrap();
            note.avatar = Some(cached_rx);
            note.avatar_deadline = Some(deadline + Duration::from_secs(1));
        }
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.titles.last().unwrap(), "late nick");
        assert!(display.shown.last().unwrap().1);
    }

    #[tokio::test]
    async fn avatar_results_never_replace_fading_expired_invalidated_or_waiting_cards() {
        use super::super::avatar::{Profile, Status};
        #[derive(Default)]
        struct Display {
            shown: Vec<(f32, bool)>,
            refreshes: usize,
        }
        impl NativeDisplay for Display {
            fn check(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
            fn show(&mut self, card: &NativeCard, alpha: f32) -> Result<(), OverlayReason> {
                self.shown.push((alpha, card.avatar.is_some()));
                Ok(())
            }
            fn refresh(&mut self, _card: &NativeCard) -> Result<bool, OverlayReason> {
                self.refreshes += 1;
                Ok(true)
            }
            fn hide(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
        }
        let ready = || {
            Status::Ready(Profile {
                bytes: Some(Arc::new(vec![1])),
                nickname: None,
                completed: std::time::Instant::now(),
                icon_source: "global",
                fetch_ms: 1,
            })
        };
        let base = std::time::Instant::now();
        let clock = Arc::new(Mutex::new(base));
        let shared: SharedClock = {
            let clock = Arc::clone(&clock);
            Arc::new(move || *clock.lock().unwrap())
        };
        let sound_only = Arc::new(AtomicBool::new(false));
        let (sender, _routing, routes) = Routes::new_with_clock(
            OverlayMode::Native,
            Client::new(),
            Arc::clone(&sound_only),
            Arc::clone(&shared),
        );
        let queue = Arc::new(NativeQueue::with_clock(shared));
        routes.selection.send_replace(Selection {
            reason: OverlayReason::NativeReady,
            destination: Some(Destination::Native(Arc::clone(&queue))),
        });
        let at = |millis| *clock.lock().unwrap() = base + Duration::from_millis(millis);
        let attach = |id: u64, receiver| {
            queue.state.lock().unwrap().active_mut(id).unwrap().avatar = Some(receiver);
        };
        let mut display = Display::default();
        let mut id = None;

        // A fetch that never answers does not delay the card or its schedule.
        assert!(
            sender
                .send_notification("slow", "body", None, "", 0.0, 1.0)
                .await
        );
        let wait = step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.shown.len(), 1);
        assert!(wait.unwrap() <= FADE_FRAME);
        let (slow_tx, slow_rx) = watch::channel(Status::Pending);
        attach(id.unwrap(), slow_rx);
        at(500);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.refreshes, 0);
        // The result is first seen during the fade-out: nothing is transmitted.
        slow_tx.send(ready()).unwrap();
        at(900);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert!(id.is_some());
        assert_eq!(display.refreshes, 0);
        // Nor after the card is hidden.
        at(2000);
        step_native(&queue, &mut display, &mut id).unwrap();
        step_native(&queue, &mut display, &mut id).unwrap();
        assert!(id.is_none());
        assert_eq!((display.shown.len(), display.refreshes), (1, 0));

        // A card invalidated by the sound-only switch is hidden, not refreshed.
        assert!(
            sender
                .send_notification("muted", "body", None, "", 0.0, 1.0)
                .await
        );
        step_native(&queue, &mut display, &mut id).unwrap();
        let (_muted_tx, muted_rx) = watch::channel(ready());
        attach(id.unwrap(), muted_rx);
        sound_only.store(true, Ordering::SeqCst);
        at(2500);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert!(id.is_none());
        assert_eq!((display.shown.len(), display.refreshes), (2, 0));
        sound_only.store(false, Ordering::SeqCst);

        // A card that waited past the window still draws the finished result at once.
        assert!(
            sender
                .send_notification("queued", "body", None, "", 0.0, 1.0)
                .await
        );
        let (_queued_tx, queued_rx) = watch::channel(ready());
        let mut state = queue.state.lock().unwrap();
        let queued_id = state
            .sample_next(FADE_FRAME, native_display_duration)
            .unwrap()
            .id;
        let note = state.active_mut(queued_id).unwrap();
        note.avatar = Some(queued_rx);
        note.avatar_deadline = Some(base);
        let card = NativeCard::from(&*note);
        assert!(card.avatar.is_some() && card.profile_applied);
        assert_eq!((card.icon_source, card.sender_source), ("global", "none"));

        // A looked-up nickname fills a gap but never overrides the RPC nickname.
        let Status::Ready(mut profile) = ready() else {
            unreachable!()
        };
        profile.nickname = Some("looked up".into());
        let (_nick_tx, nick_rx) = watch::channel(Status::Ready(profile));
        note.avatar = Some(nick_rx);
        note.sender_name = Some("from rpc".into());
        note.sender_source = "global";
        let card = NativeCard::from(&*note);
        assert_eq!(
            (card.title.as_str(), card.sender_source),
            ("looked up", "rest-member")
        );
        note.sender_source = super::super::SENDER_SOURCE_RPC_MEMBER;
        let card = NativeCard::from(&*note);
        assert_eq!(
            (card.title.as_str(), card.sender_source),
            ("from rpc", super::super::SENDER_SOURCE_RPC_MEMBER)
        );
    }

    #[test]
    fn avatar_refresh_keeps_multi_line_cards_and_skips_size_changes() {
        struct Surface(usize);
        impl NotificationSurface for Surface {
            fn set_width(&self, _: f32) -> Result<(), OverlayError> {
                Ok(())
            }
            fn set_transform(&self, _: OverlayTransform) -> Result<(), OverlayError> {
                Ok(())
            }
            fn controller_indices(&self) -> (Option<u32>, Option<u32>) {
                (Some(1), Some(2))
            }
            fn probe_display(&self) -> Result<(), OverlayError> {
                Ok(())
            }
            fn present_card(
                &mut self,
                _: f32,
                render: &mut dyn FnMut() -> overlay_render::RgbaFrame,
            ) -> Result<(), OverlayReason> {
                render();
                self.0 += 1;
                Ok(())
            }
            fn set_alpha(&self, _: f32) -> Result<(), OverlayError> {
                Ok(())
            }
            fn hide_overlay(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
        }
        let Ok(mut fonts) = overlay_render::OverlayFonts::load_windows() else {
            return;
        };
        let config = Config::default();
        let (_updates, receiver) =
            watch::channel(settings_page::SettingsValues::from_config(&config));
        let mut surface = Surface(0);
        let mut native =
            NativeOverlay::activate(&config, receiver, |_, _| false, &mut surface).unwrap();
        let mut display = native.as_display(&mut surface, &mut fonts);
        let mut card = NativeCard {
            title: "sample".into(),
            content: "title line\nmessage".into(),
            sound_path: String::new(),
            volume: 0.0,
            avatar: None,
            profile_applied: false,
            sender_source: "global",
            icon_source: "default",
            fetch_ms: None,
            cache_hit: false,
        };
        display.show(&card, 1.0).unwrap();
        assert!(display.native.last_size.unwrap().1 > 120);
        assert!(display.refresh(&card).unwrap());
        card.title = "a long server nickname ".repeat(4);
        assert!(!display.refresh(&card).unwrap());
        assert_eq!(surface.0, 2);
    }

    #[tokio::test]
    async fn avatar_refresh_window_starts_when_queued_card_is_first_shown() {
        use super::super::avatar::{Profile, Status};
        #[derive(Default)]
        struct Display {
            shown: Vec<(String, bool)>,
            refreshes: Vec<(String, bool)>,
        }
        impl NativeDisplay for Display {
            fn check(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
            fn show(&mut self, card: &NativeCard, _alpha: f32) -> Result<(), OverlayReason> {
                self.shown.push((card.title.clone(), card.avatar.is_some()));
                Ok(())
            }
            fn refresh(&mut self, card: &NativeCard) -> Result<bool, OverlayReason> {
                self.refreshes
                    .push((card.title.clone(), card.avatar.is_some()));
                Ok(true)
            }
            fn hide(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
        }
        let base = std::time::Instant::now();
        let clock = Arc::new(Mutex::new(base));
        let shared: SharedClock = {
            let clock = Arc::clone(&clock);
            Arc::new(move || *clock.lock().unwrap())
        };
        let (sender, _routing, routes) = Routes::new_with_clock(
            OverlayMode::Native,
            Client::new(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&shared),
        );
        let queue = Arc::new(NativeQueue::with_clock(shared));
        routes.selection.send_replace(Selection {
            reason: OverlayReason::NativeReady,
            destination: Some(Destination::Native(Arc::clone(&queue))),
        });
        let at = |millis| *clock.lock().unwrap() = base + Duration::from_millis(millis);
        let mut display = Display::default();
        let mut id = None;

        // Card 1 occupies the overlay for 3 seconds while Card 2 waits in the queue.
        assert!(
            sender
                .send_notification("first", "body", None, "", 0.0, 3.0)
                .await
        );
        step_native(&queue, &mut display, &mut id).unwrap();
        assert!(
            sender
                .send_notification("second", "body", None, "", 0.0, 3.0)
                .await
        );
        let (tx, rx) = watch::channel(Status::Pending);
        let mut attached = false;
        queue.state.lock().unwrap().retain_pending(|note| {
            if note.title == "second" {
                assert!(note.avatar_deadline.is_none());
                note.avatar = Some(rx.clone());
                attached = true;
            }
            true
        });
        assert!(attached);

        // Card 2 is first displayed 3 seconds after enqueue; its 800 ms window starts here.
        at(3_000);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.shown.len(), 2);
        assert_eq!(display.shown[1], ("second".into(), false));
        {
            let mut state = queue.state.lock().unwrap();
            let note = state.active_mut(id.unwrap()).unwrap();
            assert_eq!(
                note.avatar_deadline,
                Some(base + Duration::from_millis(3_800))
            );
        }

        // Still pending at full opacity: 50 ms polling stays active inside the display window.
        at(3_200);
        let wait = step_native(&queue, &mut display, &mut id).unwrap().unwrap();
        assert!(wait <= Duration::from_millis(50));
        assert!(display.refreshes.is_empty());

        // Resolved 500 ms after first display (3.5 s after enqueue): card is refreshed.
        tx.send(Status::Ready(Profile {
            bytes: Some(Arc::new(vec![7])),
            nickname: Some("delayed nick".into()),
            completed: base + Duration::from_millis(3_500),
            icon_source: "guild",
            fetch_ms: 3_500,
        }))
        .unwrap();
        at(3_500);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.refreshes, [("delayed nick".into(), true)]);
        assert!(
            queue
                .state
                .lock()
                .unwrap()
                .active_mut(id.unwrap())
                .unwrap()
                .avatar_presented
        );

        // Card 3 resolves 801 ms after its own first display: outside the window, no refresh.
        assert!(
            sender
                .send_notification("third", "body", None, "", 0.0, 3.0)
                .await
        );
        let (late_tx, late_rx) = watch::channel(Status::Pending);
        queue.state.lock().unwrap().retain_pending(|note| {
            if note.title == "third" {
                note.avatar = Some(late_rx.clone());
            }
            true
        });
        at(6_000);
        step_native(&queue, &mut display, &mut id).unwrap();
        late_tx
            .send(Status::Ready(Profile {
                bytes: Some(Arc::new(vec![8])),
                nickname: Some("too late".into()),
                completed: base + Duration::from_millis(6_801),
                icon_source: "guild",
                fetch_ms: 801,
            }))
            .unwrap();
        at(6_850);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.refreshes.len(), 1);
    }

    #[tokio::test]
    async fn avatar_refresh_size_skip_leaves_avatar_unpresented_until_next_notification() {
        use super::super::avatar::{Profile, Status};
        #[derive(Default)]
        struct Display {
            shown: Vec<(String, bool)>,
            refresh_attempts: usize,
            allow_refresh: bool,
        }
        impl NativeDisplay for Display {
            fn check(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
            fn show(&mut self, card: &NativeCard, _alpha: f32) -> Result<(), OverlayReason> {
                self.shown.push((card.title.clone(), card.avatar.is_some()));
                Ok(())
            }
            fn refresh(&mut self, _card: &NativeCard) -> Result<bool, OverlayReason> {
                self.refresh_attempts += 1;
                Ok(self.allow_refresh)
            }
            fn hide(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
        }
        let base = std::time::Instant::now();
        let clock = Arc::new(Mutex::new(base));
        let shared: SharedClock = {
            let clock = Arc::clone(&clock);
            Arc::new(move || *clock.lock().unwrap())
        };
        let (sender, _routing, routes) = Routes::new_with_clock(
            OverlayMode::Native,
            Client::new(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&shared),
        );
        let queue = Arc::new(NativeQueue::with_clock(shared));
        routes.selection.send_replace(Selection {
            reason: OverlayReason::NativeReady,
            destination: Some(Destination::Native(Arc::clone(&queue))),
        });
        let at = |millis| *clock.lock().unwrap() = base + Duration::from_millis(millis);
        let mut display = Display::default();
        let mut id = None;

        assert!(
            sender
                .send_notification("short", "body", None, "", 0.0, 1.0)
                .await
        );
        step_native(&queue, &mut display, &mut id).unwrap();
        let (tx, rx) = watch::channel(Status::Pending);
        let cached_rx = rx.clone();
        queue
            .state
            .lock()
            .unwrap()
            .active_mut(id.unwrap())
            .unwrap()
            .avatar = Some(rx);
        tx.send(Status::Ready(Profile {
            bytes: Some(Arc::new(vec![9])),
            nickname: Some("much longer guild nickname".into()),
            completed: base + Duration::from_millis(100),
            icon_source: "guild",
            fetch_ms: 100,
        }))
        .unwrap();

        // Size mismatch skips the in-place refresh: avatar_presented stays false,
        // and the visible card is not re-evaluated on later ticks.
        at(250);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.refresh_attempts, 1);
        assert!(
            !queue
                .state
                .lock()
                .unwrap()
                .active_mut(id.unwrap())
                .unwrap()
                .avatar_presented
        );
        at(500);
        step_native(&queue, &mut display, &mut id).unwrap();
        at(800);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(display.refresh_attempts, 1);

        // Expire the first card; the next notification applies both nick and avatar at initial draw.
        at(1_500);
        step_native(&queue, &mut display, &mut id).unwrap();
        assert!(id.is_none());
        assert!(
            sender
                .send_notification("short", "next body", None, "", 0.0, 1.0)
                .await
        );
        queue.state.lock().unwrap().retain_pending(|note| {
            note.avatar = Some(cached_rx.clone());
            true
        });
        step_native(&queue, &mut display, &mut id).unwrap();
        assert_eq!(
            display.shown,
            [
                ("short".into(), false),
                ("much longer guild nickname".into(), true),
            ]
        );
        assert!(
            queue
                .state
                .lock()
                .unwrap()
                .active_mut(id.unwrap())
                .unwrap()
                .avatar_presented
        );
    }

    #[tokio::test]
    async fn native_queue_with_injected_clock_drives_presenter_fade_dedup_burst_and_expiry() {
        use super::super::{
            overlay_present::{OverlayPresenter, OverlayRawTarget},
            overlay_queue::MAX_NOTIFICATIONS,
            overlay_render::RgbaFrame,
        };
        use crate::diagnostics::{Diagnostics, Source};

        #[derive(Default)]
        struct CountingTarget {
            uploads: usize,
        }
        impl OverlayRawTarget for CountingTarget {
            type Error = &'static str;
            fn set_overlay_raw(&mut self, _frame: &RgbaFrame) -> Result<(), Self::Error> {
                self.uploads += 1;
                Ok(())
            }
        }
        struct PresentingDisplay {
            presenter: OverlayPresenter<CountingTarget>,
            renders: usize,
            shown: Vec<(String, f32)>,
            fades: Vec<f32>,
            hides: usize,
            anchor_ready: bool,
        }
        impl PresentingDisplay {
            fn new() -> Self {
                Self {
                    presenter: OverlayPresenter::new(CountingTarget::default()),
                    renders: 0,
                    shown: Vec::new(),
                    fades: Vec::new(),
                    hides: 0,
                    anchor_ready: true,
                }
            }
        }
        impl NativeDisplay for PresentingDisplay {
            fn check(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
            fn anchor_ready(&self) -> bool {
                self.anchor_ready
            }
            fn show(&mut self, card: &NativeCard, alpha: f32) -> Result<(), OverlayReason> {
                let tag = card.title.bytes().fold(0u8, u8::wrapping_add);
                self.presenter
                    .present(true, || {
                        self.renders += 1;
                        Ok(RgbaFrame::test_frame(tag))
                    })
                    .map_err(|_| OverlayReason::NativeDisplayFailed)?;
                self.shown.push((card.title.clone(), alpha));
                Ok(())
            }
            fn fade(&mut self, alpha: f32) -> Result<(), OverlayReason> {
                self.fades.push(alpha);
                Ok(())
            }
            fn hide(&mut self) -> Result<(), OverlayReason> {
                self.presenter
                    .present(false, || panic!("rendered while hidden"))
                    .map_err(|_| OverlayReason::NativeDisplayFailed)?;
                self.hides += 1;
                Ok(())
            }
        }

        let base = std::time::Instant::now();
        let clock_state = Arc::new(Mutex::new(base));
        let clock: SharedClock = {
            let clock_state = Arc::clone(&clock_state);
            Arc::new(move || *clock_state.lock().unwrap())
        };
        let advance = |delta: Duration| {
            *clock_state.lock().unwrap() += delta;
        };

        let log = Diagnostics::default();
        let sound_only = Arc::new(AtomicBool::new(false));
        let (sender, _routing, routes) = Routes::new_with_clock(
            OverlayMode::Native,
            Client::new(),
            sound_only.clone(),
            clock,
        );
        let sender = sender.with_trace(log.trace(Source::Live));
        let queue = Arc::new(NativeQueue::with_clock(Arc::clone(&routes.clock)));
        routes.selection.send_replace(Selection {
            reason: OverlayReason::NativeReady,
            destination: Some(Destination::Native(Arc::clone(&queue))),
        });

        let mut display = PresentingDisplay::new();
        let mut shown_id = None;

        // Idle queue does not render.
        assert_eq!(step_native(&queue, &mut display, &mut shown_id), Ok(None));
        assert_eq!(display.renders, 0);
        assert_eq!(display.presenter.target().uploads, 0);

        // Default 5s display time (duration = 0.0 falls back to DEFAULT_DISPLAY_TIME) + 0.2s fades.
        assert!(
            sender
                .send_notification("first", "hello", None, "", 0.0, 0.0)
                .await
        );
        // Duplicate while queued is suppressed.
        assert!(
            !sender
                .send_notification("first", "hello", None, "", 0.0, 0.0)
                .await
        );
        assert_eq!(
            step_native(&queue, &mut display, &mut shown_id),
            Ok(Some(FADE_FRAME))
        );
        assert_eq!(display.shown, vec![("first".into(), 0.0)]);
        assert_eq!(display.renders, 1);
        assert_eq!(display.presenter.target().uploads, 1);
        // Duplicate while active is suppressed.
        assert!(
            !sender
                .send_notification("first", "hello", None, "", 0.0, 0.0)
                .await
        );

        // Fade-in: 100ms -> 0.5, 200ms -> 1.0 (then sleeps 4600ms across plateau).
        advance(Duration::from_millis(100));
        assert_eq!(
            step_native(&queue, &mut display, &mut shown_id),
            Ok(Some(FADE_FRAME))
        );
        assert_eq!(display.fades.last().copied(), Some(0.5));
        advance(Duration::from_millis(100));
        assert_eq!(
            step_native(&queue, &mut display, &mut shown_id),
            Ok(Some(Duration::from_millis(4_600)))
        );
        assert_eq!(display.fades.last().copied(), Some(1.0));
        // Fade ticks never re-render or re-upload texture.
        assert_eq!(display.renders, 1);
        assert_eq!(display.presenter.target().uploads, 1);

        // Fade-out: 4800ms -> 1.0, 4900ms -> 0.5, 5000ms -> hidden.
        advance(Duration::from_millis(4_600));
        assert_eq!(
            step_native(&queue, &mut display, &mut shown_id),
            Ok(Some(FADE_FRAME))
        );
        assert_eq!(display.fades.last().copied(), Some(1.0));
        advance(Duration::from_millis(100));
        assert_eq!(
            step_native(&queue, &mut display, &mut shown_id),
            Ok(Some(FADE_FRAME))
        );
        assert_eq!(display.fades.last().copied(), Some(0.5));
        advance(Duration::from_millis(100));
        assert_eq!(step_native(&queue, &mut display, &mut shown_id), Ok(None));
        assert_eq!(display.hides, 1);
        assert!(shown_id.is_none());

        // Same notification is accepted again after expiry.
        assert!(
            sender
                .send_notification("first", "hello", None, "", 0.0, 5.0)
                .await
        );
        assert!(step_native(&queue, &mut display, &mut shown_id)
            .unwrap()
            .is_some());

        // Burst of 100 notifications while active is capped at MAX_NOTIFICATIONS (1 active + 7 waiting).
        for i in 0..100 {
            assert!(
                sender
                    .send_notification(&format!("burst-{i}"), "body", None, "", 0.0, 5.0)
                    .await
            );
        }
        assert!(
            !sender
                .send_notification("burst-99", "body", None, "", 0.0, 5.0)
                .await
        );
        // Advance past the 15s TTL of all queued notifications (and past the 5s display of "first"):
        // expired queued items must all be discarded and never rendered.
        let renders_before_expiry = display.renders;
        advance(Duration::from_secs(16));
        assert_eq!(step_native(&queue, &mut display, &mut shown_id), Ok(None));
        assert_eq!(display.renders, renders_before_expiry);
        assert!(display
            .shown
            .iter()
            .all(|(title, _)| !title.starts_with("burst-")));

        // Verify sound-only and unavailable anchor never render.
        sound_only.store(true, Ordering::SeqCst);
        assert!(
            sender
                .send_notification("hidden-sound", "secret", None, "default", 0.5, 5.0)
                .await
        );
        assert_eq!(step_native(&queue, &mut display, &mut shown_id), Ok(None));
        assert_eq!(display.renders, renders_before_expiry);
        sound_only.store(false, Ordering::SeqCst);
        display.anchor_ready = false;
        assert!(
            sender
                .send_notification("no-controller", "body", None, "default", 0.5, 5.0)
                .await
        );
        assert_eq!(step_native(&queue, &mut display, &mut shown_id), Ok(None));
        assert_eq!(display.renders, renders_before_expiry);

        // Verify diagnostics recorded DropFull, DropPolicy, and DropExpired.
        let snapshot = log.snapshot();
        assert!(snapshot
            .events
            .iter()
            .any(|e| e.outcome == Outcome::DropFull));
        assert!(snapshot
            .events
            .iter()
            .any(|e| e.outcome == Outcome::DropPolicy));
        assert!(snapshot
            .events
            .iter()
            .any(|e| e.outcome == Outcome::DropExpired));

        // Burst while idle keeps only the latest MAX_NOTIFICATIONS items in FIFO order.
        display.anchor_ready = true;
        display.shown.clear();
        for i in 0..20 {
            assert!(
                sender
                    .send_notification(&format!("fifo-{i}"), "body", None, "", 0.0, 1.0)
                    .await
            );
        }
        let mut shown_titles = Vec::new();
        while step_native(&queue, &mut display, &mut shown_id)
            .unwrap()
            .is_some()
        {
            shown_titles.push(display.shown.last().unwrap().0.clone());
            advance(Duration::from_secs(1));
        }
        assert_eq!(shown_titles.len(), MAX_NOTIFICATIONS);
        assert_eq!(shown_titles.first().map(String::as_str), Some("fifo-12"));
        assert_eq!(shown_titles.last().map(String::as_str), Some("fifo-19"));
    }

    #[tokio::test]
    async fn disabled_and_xsoverlay_routes_do_not_start_native_worker_or_render() {
        for mode in [OverlayMode::Disabled, OverlayMode::Xsoverlay] {
            let config = Config {
                overlay_mode: mode,
                ..Config::default()
            };
            let (sender, service) = OverlayService::start(config, Client::new(), Arc::default());
            assert!(!OverlayService::native_worker_active());
            assert!(service.routing.borrow().native_queue().is_none());
            if mode == OverlayMode::Disabled {
                assert_eq!(
                    service.routing.status(),
                    OverlayStatus::inactive(OverlayReason::Disabled)
                );
                assert!(!send(&sender, "blocked").await);
            } else {
                assert_eq!(
                    service.routing.status().route,
                    Some(OverlayRoute::Xsoverlay)
                );
                assert_eq!(
                    service.routing.status().reason,
                    OverlayReason::ExplicitXsoverlay
                );
            }
            assert!(service.stop().await);
        }
    }

    #[test]
    fn native_overlay_service_starts_from_executor_block_on_without_panicking() {
        let executor = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        executor.block_on(async {
            let config = Config {
                overlay_mode: OverlayMode::Native,
                ..Config::default()
            };
            let (_sender, service) = OverlayService::start(config, Client::new(), Arc::default());
            assert!(service.stop().await);
            assert!(!OverlayService::native_worker_active());
        });
    }

    #[test]
    fn inactive_dashboard_skips_uploads_and_active_dashboard_bridges_input_and_views() {
        use super::super::DashboardEvent;
        use std::{cell::Cell, collections::VecDeque};

        struct FakeDashboard {
            active: bool,
            events: VecDeque<DashboardEvent>,
            panel_uploads: Cell<usize>,
            thumbnail_uploads: Cell<usize>,
        }

        impl DashboardEventSource for FakeDashboard {
            fn poll_dashboard_events(&mut self, mut on_event: impl FnMut(DashboardEvent)) {
                while let Some(event) = self.events.pop_front() {
                    on_event(event);
                }
            }
        }

        impl DashboardSurface for FakeDashboard {
            fn is_active(&self) -> bool {
                self.active
            }

            fn upload_panel(&self, frame: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                assert_eq!(frame.width(), overlay_render::DASHBOARD_WIDTH);
                assert_eq!(frame.height(), overlay_render::DASHBOARD_HEIGHT);
                self.panel_uploads.set(self.panel_uploads.get() + 1);
                Ok(())
            }

            fn upload_thumbnail(
                &self,
                frame: &overlay_render::RgbaFrame,
            ) -> Result<(), OverlayError> {
                assert_eq!(frame.width(), overlay_render::DASHBOARD_THUMBNAIL_SIZE);
                assert_eq!(frame.height(), overlay_render::DASHBOARD_THUMBNAIL_SIZE);
                self.thumbnail_uploads.set(self.thumbnail_uploads.get() + 1);
                Ok(())
            }
        }

        let mut dashboard = FakeDashboard {
            active: false,
            events: VecDeque::new(),
            panel_uploads: Cell::new(0),
            thumbnail_uploads: Cell::new(0),
        };
        let mut page = settings_page::select_tab(
            &settings_page::SettingsPage::from_config(&Config::default()),
            settings_page::SettingsTab::Overlay,
        );
        let mut input = settings_page::DashboardInput::default();
        let mut regions = overlay_render::dashboard_hit_regions(&page);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (view_tx, mut view_rx) = mpsc::unbounded_channel();
        let mut last_rendered = None;
        let mut thumbnail_uploaded = false;
        let mut timing = DashboardUploadTiming::default();
        let mut waiting = None;
        let mut render_counts = (0usize, 0usize);

        let mut synced = settings_page::SettingsValues::defaults();
        synced.overlay_y = 0.25;
        let recovery_status = page.recovery_status;
        let snapshot = |values: settings_page::SettingsValues, command_response| {
            settings_page::SettingsSnapshot {
                values,
                revision: 0,
                recovery_status,
                warning: None,
                error: None,
                command_response,
                response_id: None,
            }
        };
        view_tx.send(snapshot(synced.clone(), false)).unwrap();
        step_dashboard_with(
            &mut dashboard,
            &mut page,
            &mut input,
            &mut regions,
            &cmd_tx,
            &mut view_rx,
            &mut waiting,
            &mut last_rendered,
            &mut thumbnail_uploaded,
            &mut timing,
            &mut render_counts,
            |counts, p, r| {
                counts.0 += 1;
                overlay_render::render_settings_page(p, r)
            },
            |counts| {
                counts.1 += 1;
                overlay_render::render_dashboard_thumbnail(None)
            },
        );
        assert_eq!(page.values.overlay_y, 0.25);
        assert_eq!(render_counts, (0, 1));
        assert_eq!(dashboard.panel_uploads.get(), 0);
        assert_eq!(dashboard.thumbnail_uploads.get(), 1);
        assert!(thumbnail_uploaded);
        assert!(last_rendered.is_none());

        dashboard.active = true;
        for _ in 0..2 {
            step_dashboard_with(
                &mut dashboard,
                &mut page,
                &mut input,
                &mut regions,
                &cmd_tx,
                &mut view_rx,
                &mut waiting,
                &mut last_rendered,
                &mut thumbnail_uploaded,
                &mut timing,
                &mut render_counts,
                |counts, p, r| {
                    counts.0 += 1;
                    overlay_render::render_settings_page(p, r)
                },
                |counts| {
                    counts.1 += 1;
                    overlay_render::render_dashboard_thumbnail(None)
                },
            );
        }
        assert_eq!(render_counts, (1, 1));
        assert_eq!(dashboard.panel_uploads.get(), 1);
        assert_eq!(dashboard.thumbnail_uploads.get(), 1);

        let inc_region = regions
            .iter()
            .find(|r| {
                r.item == settings_page::SettingId::OverlayX
                    && r.part == settings_page::HitPart::Increment
            })
            .expect("OverlayX increment region")
            .rect;
        let center = [
            inc_region.x + inc_region.width * 0.5,
            inc_region.y + inc_region.height * 0.5,
        ];
        dashboard.events.push_back(DashboardEvent::Down {
            position: center,
            button: settings_page::PRIMARY_MOUSE_BUTTON,
            cursor: 0,
        });
        dashboard.events.push_back(DashboardEvent::Up {
            position: center,
            button: settings_page::PRIMARY_MOUSE_BUTTON,
            cursor: 0,
        });
        step_dashboard_with(
            &mut dashboard,
            &mut page,
            &mut input,
            &mut regions,
            &cmd_tx,
            &mut view_rx,
            &mut waiting,
            &mut last_rendered,
            &mut thumbnail_uploaded,
            &mut timing,
            &mut render_counts,
            |counts, p, r| {
                counts.0 += 1;
                overlay_render::render_settings_page(p, r)
            },
            |counts| {
                counts.1 += 1;
                overlay_render::render_dashboard_thumbnail(None)
            },
        );
        assert_eq!(
            cmd_rx.try_recv().unwrap(),
            settings_page::SettingsCommand::SaveSettings(settings_page::SettingsPatch {
                overlay_x: Some(0.05),
                ..settings_page::SettingsPatch::default()
            })
        );
        assert!(cmd_rx.try_recv().is_err());
        assert!(page.is_dirty());
        assert_eq!(dashboard.panel_uploads.get(), 2);
        assert_eq!(dashboard.thumbnail_uploads.get(), 1);

        synced.overlay_x = 0.05;
        view_tx.send(snapshot(synced.clone(), true)).unwrap();
        step_dashboard_with(
            &mut dashboard,
            &mut page,
            &mut input,
            &mut regions,
            &cmd_tx,
            &mut view_rx,
            &mut waiting,
            &mut last_rendered,
            &mut thumbnail_uploaded,
            &mut timing,
            &mut render_counts,
            |counts, p, r| {
                counts.0 += 1;
                overlay_render::render_settings_page(p, r)
            },
            |counts| {
                counts.1 += 1;
                overlay_render::render_dashboard_thumbnail(None)
            },
        );
        assert!(!page.is_dirty());
        assert_eq!(page.values.overlay_x, 0.05);
        assert_eq!(dashboard.panel_uploads.get(), 3);

        dashboard.active = false;
        synced.overlay_x = 0.10;
        view_tx.send(snapshot(synced, false)).unwrap();
        step_dashboard_with(
            &mut dashboard,
            &mut page,
            &mut input,
            &mut regions,
            &cmd_tx,
            &mut view_rx,
            &mut waiting,
            &mut last_rendered,
            &mut thumbnail_uploaded,
            &mut timing,
            &mut render_counts,
            |counts, p, r| {
                counts.0 += 1;
                overlay_render::render_settings_page(p, r)
            },
            |counts| {
                counts.1 += 1;
                overlay_render::render_dashboard_thumbnail(None)
            },
        );
        assert_eq!(page.values.overlay_x, 0.10);
        assert_eq!(dashboard.panel_uploads.get(), 3);
        assert_eq!(dashboard.thumbnail_uploads.get(), 1);

        // Two clicks arriving in one event batch must emit only one command.
        dashboard.active = true;
        for _ in 0..2 {
            dashboard.events.push_back(DashboardEvent::Down {
                position: center,
                button: settings_page::PRIMARY_MOUSE_BUTTON,
                cursor: 0,
            });
            dashboard.events.push_back(DashboardEvent::Up {
                position: center,
                button: settings_page::PRIMARY_MOUSE_BUTTON,
                cursor: 0,
            });
        }
        macro_rules! step {
            () => {
                step_dashboard_with(
                    &mut dashboard,
                    &mut page,
                    &mut input,
                    &mut regions,
                    &cmd_tx,
                    &mut view_rx,
                    &mut waiting,
                    &mut last_rendered,
                    &mut thumbnail_uploaded,
                    &mut timing,
                    &mut render_counts,
                    |_, p, r| overlay_render::render_settings_page(p, r),
                    |_| overlay_render::render_dashboard_thumbnail(None),
                );
            };
        }
        step!();
        assert!(waiting.is_some());
        assert!(cmd_rx.try_recv().is_ok());
        assert!(cmd_rx.try_recv().is_err());
        let mut response = snapshot(page.values.clone(), true);
        response.warning = Some("conflict".into());
        response.error = Some("failed".into());
        response.recovery_status.state = super::super::supervisor::RecoveryState::Paused;
        view_tx.send(response).unwrap();
        step!();
        assert!(waiting.is_none());
        assert_eq!(page.last_error.as_deref(), Some("failed"));
        assert_eq!(page.last_warning.as_deref(), Some("conflict"));
        assert_eq!(
            page.recovery_status.state,
            super::super::supervisor::RecoveryState::Paused
        );

        macro_rules! click {
            () => {
                dashboard.events.push_back(DashboardEvent::Down {
                    position: center,
                    button: settings_page::PRIMARY_MOUSE_BUTTON,
                    cursor: 0,
                });
                dashboard.events.push_back(DashboardEvent::Up {
                    position: center,
                    button: settings_page::PRIMARY_MOUSE_BUTTON,
                    cursor: 0,
                });
            };
        }
        click!();
        step!();
        assert!(
            cmd_rx.try_recv().is_ok(),
            "response permits the next command"
        );
        click!();
        step!();
        assert!(
            cmd_rx.try_recv().is_err(),
            "pending command blocks later events"
        );
        assert_ne!(page.values, *page.saved_values());
        let draft_before_timeout = page.values.clone();
        waiting = Some(std::time::Instant::now() - DASHBOARD_COMMAND_TIMEOUT);
        step!();
        assert_eq!(page.values, draft_before_timeout);
        assert!(waiting.is_none());
        assert!(page.last_error.as_deref().unwrap().contains("タイムアウト"));
        click!();
        step!();
        assert!(cmd_rx.try_recv().is_ok(), "timeout permits a later command");

        let before = dashboard.panel_uploads.get();
        dashboard.events.push_back(DashboardEvent::Hidden);
        step!();
        assert_eq!(dashboard.panel_uploads.get(), before);
        dashboard.events.push_back(DashboardEvent::Shown);
        step!();
        assert_eq!(dashboard.panel_uploads.get(), before + 1);
        step!();
        assert_eq!(dashboard.panel_uploads.get(), before + 1);
        dashboard.events.push_back(DashboardEvent::Deactivated);
        step!();
        assert_eq!(dashboard.panel_uploads.get(), before + 1);
        dashboard.active = false;
        dashboard.events.push_back(DashboardEvent::Activated);
        step!();
        assert_eq!(dashboard.panel_uploads.get(), before + 1);
        dashboard.active = true;
        step!();
        assert_eq!(dashboard.panel_uploads.get(), before + 2);
    }

    #[tokio::test(start_paused = true)]
    async fn dashboard_stays_alive_and_ticks_while_notification_creation_fails_and_retries() {
        use super::super::DashboardEvent;
        use std::collections::VecDeque;
        use std::sync::atomic::AtomicUsize;

        #[derive(Default)]
        struct SharedFake {
            session_connects: AtomicUsize,
            session_drops: AtomicUsize,
            dashboard_creates: AtomicUsize,
            dashboard_drops: AtomicUsize,
            dashboard_polls: AtomicUsize,
            panel_uploads: AtomicUsize,
            thumbnail_uploads: AtomicUsize,
            dashboard_active: AtomicBool,
            dashboard_events: Mutex<VecDeque<DashboardEvent>>,
            notification_attempts: AtomicUsize,
            notification_drops: AtomicUsize,
            fail_notification: AtomicBool,
            quit_requested: AtomicBool,
            steamvr_running: Mutex<Option<bool>>,
            delivered: Mutex<Vec<String>>,
            drop_order: Mutex<Vec<&'static str>>,
        }

        struct FakeSession(Arc<SharedFake>);
        impl Drop for FakeSession {
            fn drop(&mut self) {
                self.0.session_drops.fetch_add(1, Ordering::SeqCst);
                self.0.drop_order.lock().unwrap().push("session");
            }
        }

        struct FakeDash(Arc<SharedFake>);
        impl Drop for FakeDash {
            fn drop(&mut self) {
                self.0.dashboard_drops.fetch_add(1, Ordering::SeqCst);
                self.0.drop_order.lock().unwrap().push("dashboard");
            }
        }
        impl DashboardEventSource for FakeDash {
            fn poll_dashboard_events(&mut self, mut on_event: impl FnMut(DashboardEvent)) {
                self.0.dashboard_polls.fetch_add(1, Ordering::SeqCst);
                let mut events = self.0.dashboard_events.lock().unwrap();
                while let Some(ev) = events.pop_front() {
                    on_event(ev);
                }
            }
        }
        impl DashboardSurface for FakeDash {
            fn is_active(&self) -> bool {
                self.0.dashboard_active.load(Ordering::SeqCst)
            }
            fn upload_panel(&self, _frame: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                self.0.panel_uploads.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn upload_thumbnail(
                &self,
                _frame: &overlay_render::RgbaFrame,
            ) -> Result<(), OverlayError> {
                self.0.thumbnail_uploads.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        struct FakeNotif(Arc<SharedFake>);
        impl Drop for FakeNotif {
            fn drop(&mut self) {
                self.0.notification_drops.fetch_add(1, Ordering::SeqCst);
                self.0.drop_order.lock().unwrap().push("notification");
            }
        }
        impl NotificationSurface for FakeNotif {
            fn set_width(&self, _meters: f32) -> Result<(), OverlayError> {
                Ok(())
            }
            fn set_transform(&self, _transform: OverlayTransform) -> Result<(), OverlayError> {
                Ok(())
            }
            fn controller_indices(&self) -> (Option<u32>, Option<u32>) {
                (None, None)
            }
            fn probe_display(&self) -> Result<(), OverlayError> {
                Ok(())
            }
            fn present_card(
                &mut self,
                _opacity: f32,
                render: &mut dyn FnMut() -> overlay_render::RgbaFrame,
            ) -> Result<(), OverlayReason> {
                let _ = render();
                self.0.delivered.lock().unwrap().push("native".to_string());
                Ok(())
            }
            fn set_alpha(&self, _alpha: f32) -> Result<(), OverlayError> {
                Ok(())
            }
            fn hide_overlay(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
        }

        impl OverlayBackend for FakeSession {
            type Notification = FakeNotif;
            type Dashboard = FakeDash;
            type Error = OverlayError;

            fn create_notification(&self) -> Result<Self::Notification, Self::Error> {
                self.0.notification_attempts.fetch_add(1, Ordering::SeqCst);
                if self.0.fail_notification.load(Ordering::SeqCst) {
                    return Err(OverlayError::Call("CreateOverlay", 17));
                }
                Ok(FakeNotif(Arc::clone(&self.0)))
            }

            fn create_dashboard(&self) -> Result<Self::Dashboard, Self::Error> {
                self.0.dashboard_creates.fetch_add(1, Ordering::SeqCst);
                Ok(FakeDash(Arc::clone(&self.0)))
            }

            fn quit_requested(&self) -> bool {
                self.0.quit_requested.load(Ordering::SeqCst)
            }

            fn steamvr_process_running(&self) -> Option<bool> {
                *self.0.steamvr_running.lock().unwrap()
            }
        }

        struct FakeRenderer;
        impl OverlayRenderer for FakeRenderer {
            fn render_panel(
                &mut self,
                page: &settings_page::SettingsPage,
                _regions: &[settings_page::HitRegion],
            ) -> overlay_render::RgbaFrame {
                test_frame_for_page(page)
            }
            fn render_thumbnail(&mut self) -> overlay_render::RgbaFrame {
                overlay_render::RgbaFrame::test_frame(0)
            }
            fn render_notification(
                &mut self,
                _title: &str,
                _content: &str,
            ) -> overlay_render::RgbaFrame {
                overlay_render::RgbaFrame::test_frame(0)
            }
        }

        let shared = Arc::new(SharedFake {
            dashboard_active: AtomicBool::new(true),
            fail_notification: AtomicBool::new(true),
            steamvr_running: Mutex::new(Some(true)),
            ..SharedFake::default()
        });
        let config = Config {
            overlay_mode: OverlayMode::Auto,
            ..Config::default()
        };
        let (placement_tx, placement_rx) =
            watch::channel(settings_page::SettingsValues::from_config(&config));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (view_tx, view_rx) = mpsc::unbounded_channel();
        let waiting = Arc::new(Mutex::new(None));
        let dashboard = DashboardState::new(&config, cmd_tx, view_rx, Arc::clone(&waiting));
        let (sender, routing, routes) = Routes::new(
            OverlayMode::Auto,
            Client::new(),
            Arc::new(AtomicBool::new(false)),
        );
        let (stop, stopping) = oneshot::channel();
        let host = HostConfig {
            mode: OverlayMode::Auto,
            config: config.clone(),
            placement_updates: placement_rx,
            store_managed: false,
            play_audio: |_, _| false,
        };
        let connect_shared = Arc::clone(&shared);
        let xs_delivered = Arc::clone(&shared);
        let run_xs = move |mut rx: mpsc::Receiver<QueuedNotification>,
                           connected: Arc<AtomicBool>,
                           _: XsOverlaySender| {
            let xs_delivered = Arc::clone(&xs_delivered);
            async move {
                let _guard = super::super::ConnectionGuard(connected.clone());
                connected.store(true, Ordering::SeqCst);
                while let Some(note) = rx.recv().await {
                    xs_delivered
                        .delivered
                        .lock()
                        .unwrap()
                        .push(note.title.clone());
                }
            }
        };

        let task = tokio::spawn(routes.run_native_host(
            host,
            dashboard,
            stopping,
            move || {
                connect_shared
                    .session_connects
                    .fetch_add(1, Ordering::SeqCst);
                Ok((FakeSession(Arc::clone(&connect_shared)), FakeRenderer))
            },
            run_xs,
        ));

        // Let the host connect the session, create dashboard, fail notification, and fall back to XSOverlay.
        let mut changes = routing.clone();
        changes
            .0
            .wait_for(|state| state.reason == OverlayReason::NativeInitializationFailed)
            .await
            .unwrap();

        assert_eq!(shared.session_connects.load(Ordering::SeqCst), 1);
        assert_eq!(shared.session_drops.load(Ordering::SeqCst), 0);
        assert_eq!(shared.dashboard_creates.load(Ordering::SeqCst), 1);
        assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 0);
        assert_eq!(shared.notification_attempts.load(Ordering::SeqCst), 1);

        // Advance dashboard tick while notification is STILL failing and waiting for RETRY_DELAY.
        time::advance(DASHBOARD_POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert!(shared.dashboard_polls.load(Ordering::SeqCst) >= 1);
        assert_eq!(shared.thumbnail_uploads.load(Ordering::SeqCst), 1);
        assert_eq!(shared.panel_uploads.load(Ordering::SeqCst), 1);

        // Inject a click on NotificationTimeout increment while notification creation is still failing.
        let initial_page = settings_page::SettingsPage::from_config(&config);
        let region = overlay_render::dashboard_hit_regions(&initial_page)
            .into_iter()
            .find(|r| {
                r.item == settings_page::SettingId::NotificationTimeout
                    && r.part == settings_page::HitPart::Increment
            })
            .unwrap();
        let center = [
            region.rect.x + region.rect.width / 2.0,
            region.rect.y + region.rect.height / 2.0,
        ];
        {
            let mut events = shared.dashboard_events.lock().unwrap();
            events.push_back(DashboardEvent::Down {
                position: center,
                button: settings_page::PRIMARY_MOUSE_BUTTON,
                cursor: 0,
            });
            events.push_back(DashboardEvent::Up {
                position: center,
                button: settings_page::PRIMARY_MOUSE_BUTTON,
                cursor: 0,
            });
        }
        time::advance(DASHBOARD_POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(
            cmd_rx.try_recv().unwrap(),
            settings_page::SettingsCommand::SaveSettings(settings_page::SettingsPatch {
                notification_timeout: Some(6.0),
                ..settings_page::SettingsPatch::default()
            })
        );
        let mut updated = settings_page::SettingsValues::from_config(&config);
        updated.overlay_x = 0.05;
        view_tx
            .send(settings_page::SettingsSnapshot {
                revision: 1,
                values: updated,
                recovery_status: initial_page.recovery_status,
                warning: None,
                error: None,
                command_response: true,
                response_id: None,
            })
            .unwrap();
        time::advance(DASHBOARD_POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert!(shared.panel_uploads.load(Ordering::SeqCst) >= 3);

        // Advance past RETRY_DELAY with notification STILL failing: notification retries, dashboard stays intact.
        time::advance(RETRY_DELAY).await;
        tokio::task::yield_now().await;
        assert!(shared.notification_attempts.load(Ordering::SeqCst) >= 2);
        assert_eq!(shared.session_connects.load(Ordering::SeqCst), 1);
        assert_eq!(shared.session_drops.load(Ordering::SeqCst), 0);
        assert_eq!(shared.dashboard_creates.load(Ordering::SeqCst), 1);
        assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 0);

        // Now allow notification creation to succeed on the next retry: same session & dashboard!
        shared.fail_notification.store(false, Ordering::SeqCst);
        time::advance(RETRY_DELAY).await;
        changes
            .0
            .wait_for(|state| state.route() == Some(OverlayRoute::Native))
            .await
            .unwrap();
        assert_eq!(shared.session_connects.load(Ordering::SeqCst), 1);
        assert_eq!(shared.dashboard_creates.load(Ordering::SeqCst), 1);
        assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 0);
        assert!(send(&sender, "hello").await);
        tokio::task::yield_now().await;
        assert!(shared
            .delivered
            .lock()
            .unwrap()
            .iter()
            .any(|item| item == "native"));

        // Signal VREvent_Quit: host drops handles before session and later reconnects.
        shared.fail_notification.store(true, Ordering::SeqCst);
        shared.quit_requested.store(true, Ordering::SeqCst);
        time::advance(DASHBOARD_POLL_INTERVAL).await;
        changes
            .0
            .wait_for(|state| state.reason == OverlayReason::NativeDisconnected)
            .await
            .unwrap();
        assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 1);
        assert_eq!(shared.notification_drops.load(Ordering::SeqCst), 1);
        assert_eq!(shared.session_drops.load(Ordering::SeqCst), 1);
        assert_eq!(
            *shared.drop_order.lock().unwrap(),
            vec!["dashboard", "notification", "session"]
        );

        // Reconnect after RETRY_DELAY with notification still failing: dashboard comes back!
        shared.quit_requested.store(false, Ordering::SeqCst);
        time::advance(RETRY_DELAY).await;
        changes
            .0
            .wait_for(|state| state.reason == OverlayReason::NativeInitializationFailed)
            .await
            .unwrap();
        assert_eq!(shared.session_connects.load(Ordering::SeqCst), 2);
        assert_eq!(shared.dashboard_creates.load(Ordering::SeqCst), 2);

        drop(placement_tx);
        stop.send(()).unwrap();
        task.await.unwrap();
        assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 2);
        assert_eq!(shared.session_drops.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn mode_switches_keep_dashboard_instance_and_switch_notification_routes() {
        use super::super::DashboardEvent;
        use std::{
            collections::VecDeque,
            sync::atomic::{AtomicU32, AtomicUsize},
        };

        #[derive(Default)]
        struct SharedFake {
            next_dashboard_id: AtomicU32,
            current_dashboard_id: AtomicU32,
            next_notification_id: AtomicU32,
            session_connects: AtomicUsize,
            session_drops: AtomicUsize,
            dashboard_creates: AtomicUsize,
            dashboard_drops: AtomicUsize,
            dashboard_polls: AtomicUsize,
            notification_creates: AtomicUsize,
            notification_drops: AtomicUsize,
            active_notifications: AtomicUsize,
            dashboard_active: AtomicBool,
            quit_requested: AtomicBool,
            steamvr_running: Mutex<Option<bool>>,
            dashboard_events: Mutex<VecDeque<DashboardEvent>>,
            native_delivered: Mutex<Vec<String>>,
            xs_delivered: Mutex<Vec<String>>,
        }

        struct FakeSession(Arc<SharedFake>);
        struct FakeDashboard {
            id: u32,
            shared: Arc<SharedFake>,
        }
        struct FakeNotification {
            shared: Arc<SharedFake>,
        }
        struct FakeRenderer;

        impl Drop for FakeSession {
            fn drop(&mut self) {
                self.0.session_drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        impl Drop for FakeDashboard {
            fn drop(&mut self) {
                self.shared.dashboard_drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        impl DashboardEventSource for FakeDashboard {
            fn poll_dashboard_events(&mut self, mut on_event: impl FnMut(DashboardEvent)) {
                self.shared.dashboard_polls.fetch_add(1, Ordering::SeqCst);
                self.shared
                    .current_dashboard_id
                    .store(self.id, Ordering::SeqCst);
                let mut events = self.shared.dashboard_events.lock().unwrap();
                while let Some(event) = events.pop_front() {
                    on_event(event);
                }
            }
        }

        impl DashboardSurface for FakeDashboard {
            fn is_active(&self) -> bool {
                self.shared.dashboard_active.load(Ordering::SeqCst)
            }
            fn upload_panel(&self, _frame: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                Ok(())
            }
            fn upload_thumbnail(
                &self,
                _frame: &overlay_render::RgbaFrame,
            ) -> Result<(), OverlayError> {
                Ok(())
            }
        }

        impl Drop for FakeNotification {
            fn drop(&mut self) {
                self.shared
                    .active_notifications
                    .fetch_sub(1, Ordering::SeqCst);
                self.shared
                    .notification_drops
                    .fetch_add(1, Ordering::SeqCst);
            }
        }

        impl NotificationSurface for FakeNotification {
            fn set_width(&self, _meters: f32) -> Result<(), OverlayError> {
                Ok(())
            }
            fn set_transform(&self, _transform: OverlayTransform) -> Result<(), OverlayError> {
                Ok(())
            }
            fn controller_indices(&self) -> (Option<u32>, Option<u32>) {
                (None, None)
            }
            fn probe_display(&self) -> Result<(), OverlayError> {
                Ok(())
            }
            fn present_card(
                &mut self,
                _opacity: f32,
                render: &mut dyn FnMut() -> overlay_render::RgbaFrame,
            ) -> Result<(), OverlayReason> {
                let _ = render();
                self.shared
                    .native_delivered
                    .lock()
                    .unwrap()
                    .push("native".into());
                Ok(())
            }
            fn set_alpha(&self, _alpha: f32) -> Result<(), OverlayError> {
                Ok(())
            }
            fn hide_overlay(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
        }

        impl OverlayBackend for FakeSession {
            type Notification = FakeNotification;
            type Dashboard = FakeDashboard;
            type Error = OverlayError;

            fn create_notification(&self) -> Result<Self::Notification, Self::Error> {
                self.0.next_notification_id.fetch_add(1, Ordering::SeqCst);
                self.0.notification_creates.fetch_add(1, Ordering::SeqCst);
                self.0.active_notifications.fetch_add(1, Ordering::SeqCst);
                Ok(FakeNotification {
                    shared: Arc::clone(&self.0),
                })
            }
            fn create_dashboard(&self) -> Result<Self::Dashboard, Self::Error> {
                let id = self.0.next_dashboard_id.fetch_add(1, Ordering::SeqCst) + 1;
                self.0.dashboard_creates.fetch_add(1, Ordering::SeqCst);
                self.0.current_dashboard_id.store(id, Ordering::SeqCst);
                Ok(FakeDashboard {
                    id,
                    shared: Arc::clone(&self.0),
                })
            }
            fn quit_requested(&self) -> bool {
                self.0.quit_requested.load(Ordering::SeqCst)
            }
            fn steamvr_process_running(&self) -> Option<bool> {
                *self.0.steamvr_running.lock().unwrap()
            }
        }

        impl OverlayRenderer for FakeRenderer {
            fn render_panel(
                &mut self,
                page: &settings_page::SettingsPage,
                _regions: &[settings_page::HitRegion],
            ) -> overlay_render::RgbaFrame {
                test_frame_for_page(page)
            }
            fn render_thumbnail(&mut self) -> overlay_render::RgbaFrame {
                overlay_render::RgbaFrame::test_frame(1)
            }
            fn render_notification(
                &mut self,
                _title: &str,
                _content: &str,
            ) -> overlay_render::RgbaFrame {
                overlay_render::RgbaFrame::test_frame(1)
            }
        }

        let shared = Arc::new(SharedFake {
            dashboard_active: AtomicBool::new(true),
            steamvr_running: Mutex::new(Some(true)),
            ..SharedFake::default()
        });
        let config = Config {
            overlay_mode: OverlayMode::Native,
            ..Config::default()
        };
        let (placement_tx, placement_rx) =
            watch::channel(settings_page::SettingsValues::from_config(&config));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (_view_tx, view_rx) = mpsc::unbounded_channel();
        let waiting = Arc::new(Mutex::new(None));
        let dashboard = DashboardState::new(&config, cmd_tx, view_rx, Arc::clone(&waiting));
        let (sender, routing, routes) = Routes::new(
            OverlayMode::Native,
            Client::new(),
            Arc::new(AtomicBool::new(false)),
        );
        let (stop, stopping) = oneshot::channel();
        let host = HostConfig {
            mode: OverlayMode::Native,
            config: config.clone(),
            placement_updates: placement_rx,
            store_managed: false,
            play_audio: |_, _| false,
        };
        let connect_shared = Arc::clone(&shared);
        let xs_shared = Arc::clone(&shared);
        let run_xs = move |mut rx: mpsc::Receiver<QueuedNotification>,
                           connected: Arc<AtomicBool>,
                           _: XsOverlaySender| {
            let xs_shared = Arc::clone(&xs_shared);
            async move {
                let _guard = super::super::ConnectionGuard(connected.clone());
                connected.store(true, Ordering::SeqCst);
                while let Some(note) = rx.recv().await {
                    xs_shared
                        .xs_delivered
                        .lock()
                        .unwrap()
                        .push(note.title.clone());
                }
            }
        };

        let task = tokio::spawn(routes.run_native_host(
            host,
            dashboard,
            stopping,
            move || {
                connect_shared
                    .session_connects
                    .fetch_add(1, Ordering::SeqCst);
                Ok((FakeSession(Arc::clone(&connect_shared)), FakeRenderer))
            },
            run_xs,
        ));

        let mut changes = routing.clone();
        // 1. Native mode: session + dashboard #1 + notification #1 created, notification delivered to Native.
        time::timeout(
            Duration::from_secs(5),
            changes
                .0
                .wait_for(|state| state.route() == Some(OverlayRoute::Native)),
        )
        .await
        .expect("timed out waiting for Native route")
        .unwrap();
        let dashboard_id = shared.current_dashboard_id.load(Ordering::SeqCst);
        assert_eq!(dashboard_id, 1);
        assert_eq!(shared.session_connects.load(Ordering::SeqCst), 1);
        assert_eq!(shared.dashboard_creates.load(Ordering::SeqCst), 1);
        assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 0);
        assert_eq!(shared.notification_creates.load(Ordering::SeqCst), 1);
        assert_eq!(shared.active_notifications.load(Ordering::SeqCst), 1);
        assert!(send(&sender, "native-1").await);
        tokio::task::yield_now().await;
        assert_eq!(shared.native_delivered.lock().unwrap().len(), 1);

        // 2. Switch Native -> XSOverlay: same Dashboard #1, notification overlay destroyed, notifications go to XSOverlay.
        let mut next = settings_page::SettingsValues::from_config(&config);
        next.overlay_mode = OverlayMode::Xsoverlay;
        placement_tx.send_replace(next.clone());
        time::timeout(
            Duration::from_secs(5),
            changes.0.wait_for(|state| {
                state.route() == Some(OverlayRoute::Xsoverlay)
                    && state.reason == OverlayReason::ExplicitXsoverlay
            }),
        )
        .await
        .expect("timed out waiting for XSOverlay route")
        .unwrap();
        assert_eq!(shared.session_connects.load(Ordering::SeqCst), 1);
        assert_eq!(shared.session_drops.load(Ordering::SeqCst), 0);
        assert_eq!(shared.dashboard_creates.load(Ordering::SeqCst), 1);
        assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 0);
        assert_eq!(
            shared.current_dashboard_id.load(Ordering::SeqCst),
            dashboard_id
        );
        assert_eq!(shared.active_notifications.load(Ordering::SeqCst), 0);
        assert_eq!(shared.notification_drops.load(Ordering::SeqCst), 1);
        tokio::task::yield_now().await;
        assert!(send(&sender, "xs-1").await);
        tokio::task::yield_now().await;
        assert_eq!(*shared.xs_delivered.lock().unwrap(), vec!["xs-1"]);
        assert_eq!(shared.native_delivered.lock().unwrap().len(), 1);

        // 3. Switch XSOverlay -> Disabled: same Dashboard #1, no notification overlay, notifications blocked, Dashboard still operable.
        next.overlay_mode = OverlayMode::Disabled;
        placement_tx.send_replace(next.clone());
        time::timeout(
            Duration::from_secs(5),
            changes.0.wait_for(|state| {
                state.route().is_none() && state.reason == OverlayReason::Disabled
            }),
        )
        .await
        .expect("timed out waiting for Disabled route")
        .unwrap();
        assert_eq!(shared.session_connects.load(Ordering::SeqCst), 1);
        assert_eq!(shared.session_drops.load(Ordering::SeqCst), 0);
        assert_eq!(shared.dashboard_creates.load(Ordering::SeqCst), 1);
        assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 0);
        assert_eq!(
            shared.current_dashboard_id.load(Ordering::SeqCst),
            dashboard_id
        );
        assert_eq!(shared.active_notifications.load(Ordering::SeqCst), 0);
        assert!(!send(&sender, "disabled-drop").await);
        tokio::task::yield_now().await;
        assert_eq!(*shared.xs_delivered.lock().unwrap(), vec!["xs-1"]);
        assert_eq!(shared.native_delivered.lock().unwrap().len(), 1);

        // Verify Dashboard input still works while Disabled.
        let initial_page = settings_page::SettingsPage::from_config(&config);
        let region = overlay_render::dashboard_hit_regions(&initial_page)
            .into_iter()
            .find(|r| {
                r.item == settings_page::SettingId::NotificationTimeout
                    && r.part == settings_page::HitPart::Increment
            })
            .unwrap();
        let center = [
            region.rect.x + region.rect.width / 2.0,
            region.rect.y + region.rect.height / 2.0,
        ];
        {
            let mut events = shared.dashboard_events.lock().unwrap();
            events.push_back(DashboardEvent::Down {
                position: center,
                button: settings_page::PRIMARY_MOUSE_BUTTON,
                cursor: 0,
            });
            events.push_back(DashboardEvent::Up {
                position: center,
                button: settings_page::PRIMARY_MOUSE_BUTTON,
                cursor: 0,
            });
        }
        time::advance(DASHBOARD_POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert!(cmd_rx.try_recv().is_ok());
        assert_eq!(
            shared.current_dashboard_id.load(Ordering::SeqCst),
            dashboard_id
        );

        // 4. Switch Disabled -> Auto: same Dashboard #1, notification overlay recreated, notifications delivered to Native.
        next.overlay_mode = OverlayMode::Auto;
        placement_tx.send_replace(next);
        time::timeout(
            Duration::from_secs(5),
            changes
                .0
                .wait_for(|state| state.route() == Some(OverlayRoute::Native)),
        )
        .await
        .expect("timed out waiting for Auto->Native route")
        .unwrap();
        assert_eq!(shared.session_connects.load(Ordering::SeqCst), 1);
        assert_eq!(shared.session_drops.load(Ordering::SeqCst), 0);
        assert_eq!(shared.dashboard_creates.load(Ordering::SeqCst), 1);
        assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 0);
        assert_eq!(
            shared.current_dashboard_id.load(Ordering::SeqCst),
            dashboard_id
        );
        assert_eq!(shared.notification_creates.load(Ordering::SeqCst), 2);
        assert_eq!(shared.active_notifications.load(Ordering::SeqCst), 1);
        assert!(send(&sender, "auto-1").await);
        tokio::task::yield_now().await;
        assert_eq!(shared.native_delivered.lock().unwrap().len(), 2);

        drop(placement_tx);
        stop.send(()).unwrap();
        task.await.unwrap();
        assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 1);
        assert_eq!(shared.notification_drops.load(Ordering::SeqCst), 2);
        assert_eq!(shared.session_drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn xsoverlay_and_disabled_hosts_keep_dashboard_and_reconnect_after_quit() {
        use super::super::DashboardEvent;
        use std::sync::atomic::AtomicUsize;

        #[derive(Default)]
        struct SharedFake {
            session_connects: AtomicUsize,
            session_drops: AtomicUsize,
            dashboard_creates: AtomicUsize,
            dashboard_drops: AtomicUsize,
            dashboard_polls: AtomicUsize,
            notification_creates: AtomicUsize,
            quit_requested: AtomicBool,
            steamvr_running: Mutex<Option<bool>>,
            xs_delivered: Mutex<Vec<String>>,
        }
        struct FakeSession(Arc<SharedFake>);
        struct FakeDashboard(Arc<SharedFake>);
        struct FakeNotification;
        struct FakeRenderer;

        impl Drop for FakeSession {
            fn drop(&mut self) {
                self.0.session_drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        impl Drop for FakeDashboard {
            fn drop(&mut self) {
                self.0.dashboard_drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        impl DashboardEventSource for FakeDashboard {
            fn poll_dashboard_events(&mut self, _: impl FnMut(DashboardEvent)) {
                self.0.dashboard_polls.fetch_add(1, Ordering::SeqCst);
            }
        }
        impl DashboardSurface for FakeDashboard {
            fn is_active(&self) -> bool {
                true
            }
            fn upload_panel(&self, _: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                Ok(())
            }
            fn upload_thumbnail(&self, _: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                Ok(())
            }
        }
        impl NotificationSurface for FakeNotification {
            fn set_width(&self, _: f32) -> Result<(), OverlayError> {
                Ok(())
            }
            fn set_transform(&self, _: OverlayTransform) -> Result<(), OverlayError> {
                Ok(())
            }
            fn controller_indices(&self) -> (Option<u32>, Option<u32>) {
                (None, None)
            }
            fn probe_display(&self) -> Result<(), OverlayError> {
                Ok(())
            }
            fn present_card(
                &mut self,
                _: f32,
                _: &mut dyn FnMut() -> overlay_render::RgbaFrame,
            ) -> Result<(), OverlayReason> {
                Ok(())
            }
            fn set_alpha(&self, _: f32) -> Result<(), OverlayError> {
                Ok(())
            }
            fn hide_overlay(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
        }
        impl OverlayBackend for FakeSession {
            type Notification = FakeNotification;
            type Dashboard = FakeDashboard;
            type Error = OverlayError;
            fn create_notification(&self) -> Result<Self::Notification, Self::Error> {
                self.0.notification_creates.fetch_add(1, Ordering::SeqCst);
                Ok(FakeNotification)
            }
            fn create_dashboard(&self) -> Result<Self::Dashboard, Self::Error> {
                self.0.dashboard_creates.fetch_add(1, Ordering::SeqCst);
                Ok(FakeDashboard(Arc::clone(&self.0)))
            }
            fn quit_requested(&self) -> bool {
                self.0.quit_requested.load(Ordering::SeqCst)
            }
            fn steamvr_process_running(&self) -> Option<bool> {
                *self.0.steamvr_running.lock().unwrap()
            }
        }
        impl OverlayRenderer for FakeRenderer {
            fn render_panel(
                &mut self,
                page: &settings_page::SettingsPage,
                _: &[settings_page::HitRegion],
            ) -> overlay_render::RgbaFrame {
                test_frame_for_page(page)
            }
            fn render_thumbnail(&mut self) -> overlay_render::RgbaFrame {
                overlay_render::RgbaFrame::test_frame(1)
            }
            fn render_notification(&mut self, _: &str, _: &str) -> overlay_render::RgbaFrame {
                overlay_render::RgbaFrame::test_frame(1)
            }
        }

        for mode in [OverlayMode::Xsoverlay, OverlayMode::Disabled] {
            let shared = Arc::new(SharedFake {
                steamvr_running: Mutex::new(Some(true)),
                ..SharedFake::default()
            });
            let config = Config {
                overlay_mode: mode,
                ..Config::default()
            };
            let (_placement_tx, placement_rx) =
                watch::channel(settings_page::SettingsValues::from_config(&config));
            let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
            let (_view_tx, view_rx) = mpsc::unbounded_channel();
            let dashboard =
                DashboardState::new(&config, cmd_tx, view_rx, Arc::new(Mutex::new(None)));
            let (sender, routing, routes) =
                Routes::new(mode, Client::new(), Arc::new(AtomicBool::new(false)));
            let (stop, stopping) = oneshot::channel();
            let host = HostConfig {
                mode,
                config: config.clone(),
                placement_updates: placement_rx,
                store_managed: false,
                play_audio: |_, _| false,
            };
            let connect_shared = Arc::clone(&shared);
            let xs_shared = Arc::clone(&shared);
            let run_xs = move |mut rx: mpsc::Receiver<QueuedNotification>,
                               connected: Arc<AtomicBool>,
                               _: XsOverlaySender| {
                let xs_shared = Arc::clone(&xs_shared);
                async move {
                    let _guard = super::super::ConnectionGuard(connected.clone());
                    connected.store(true, Ordering::SeqCst);
                    while let Some(note) = rx.recv().await {
                        xs_shared
                            .xs_delivered
                            .lock()
                            .unwrap()
                            .push(note.title.clone());
                    }
                }
            };
            let task = tokio::spawn(routes.run_native_host(
                host,
                dashboard,
                stopping,
                move || {
                    connect_shared
                        .session_connects
                        .fetch_add(1, Ordering::SeqCst);
                    Ok((FakeSession(Arc::clone(&connect_shared)), FakeRenderer))
                },
                run_xs,
            ));

            tokio::task::yield_now().await;
            time::advance(DASHBOARD_POLL_INTERVAL).await;
            tokio::task::yield_now().await;
            assert_eq!(shared.session_connects.load(Ordering::SeqCst), 1);
            assert_eq!(shared.dashboard_creates.load(Ordering::SeqCst), 1);
            assert_eq!(shared.notification_creates.load(Ordering::SeqCst), 0);
            assert!(shared.dashboard_polls.load(Ordering::SeqCst) >= 1);
            if mode == OverlayMode::Xsoverlay {
                assert_eq!(routing.status().route, Some(OverlayRoute::Xsoverlay));
                assert_eq!(routing.status().reason, OverlayReason::ExplicitXsoverlay);
                assert!(send(&sender, "xs-live").await);
                tokio::task::yield_now().await;
                assert_eq!(*shared.xs_delivered.lock().unwrap(), vec!["xs-live"]);
            } else {
                assert_eq!(
                    routing.status(),
                    OverlayStatus::inactive(OverlayReason::Disabled)
                );
                assert!(!send(&sender, "blocked").await);
            }

            // SteamVR exits: Dashboard + Session drop; XSOverlay route stays up / Disabled stays Disabled.
            shared.quit_requested.store(true, Ordering::SeqCst);
            time::advance(DASHBOARD_POLL_INTERVAL).await;
            tokio::task::yield_now().await;
            assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 1);
            assert_eq!(shared.session_drops.load(Ordering::SeqCst), 1);
            if mode == OverlayMode::Xsoverlay {
                assert_eq!(routing.status().route, Some(OverlayRoute::Xsoverlay));
                assert_eq!(routing.status().reason, OverlayReason::ExplicitXsoverlay);
            } else {
                assert_eq!(
                    routing.status(),
                    OverlayStatus::inactive(OverlayReason::Disabled)
                );
            }

            // SteamVR restarts after RETRY_DELAY: Dashboard reconnects without creating notification overlay.
            shared.quit_requested.store(false, Ordering::SeqCst);
            tokio::task::yield_now().await;
            time::advance(RETRY_DELAY).await;
            tokio::task::yield_now().await;
            assert_eq!(shared.session_connects.load(Ordering::SeqCst), 2);
            assert_eq!(shared.dashboard_creates.load(Ordering::SeqCst), 2);
            assert_eq!(shared.notification_creates.load(Ordering::SeqCst), 0);

            stop.send(()).unwrap();
            task.await.unwrap();
            assert_eq!(shared.dashboard_drops.load(Ordering::SeqCst), 2);
            assert_eq!(shared.session_drops.load(Ordering::SeqCst), 2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn inactive_dashboard_skips_rapid_polling_rendering_and_uploads() {
        #[derive(Default)]
        struct SharedFake {
            dashboard_active: AtomicBool,
            dashboard_polls: AtomicUsize,
            panel_renders: AtomicUsize,
            panel_uploads: AtomicUsize,
        }
        struct FakeDashboard(Arc<SharedFake>);
        impl DashboardEventSource for FakeDashboard {
            fn poll_dashboard_events(&mut self, _f: impl FnMut(super::super::DashboardEvent)) {
                self.0.dashboard_polls.fetch_add(1, Ordering::SeqCst);
            }
        }
        impl DashboardSurface for FakeDashboard {
            fn is_active(&self) -> bool {
                self.0.dashboard_active.load(Ordering::SeqCst)
            }
            fn upload_panel(&self, _: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                self.0.panel_uploads.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn upload_thumbnail(&self, _: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                Ok(())
            }
        }
        struct FakeNotification;
        impl NotificationSurface for FakeNotification {
            fn set_width(&self, _: f32) -> Result<(), OverlayError> {
                Ok(())
            }
            fn set_transform(&self, _: OverlayTransform) -> Result<(), OverlayError> {
                Ok(())
            }
            fn controller_indices(&self) -> (Option<u32>, Option<u32>) {
                (None, None)
            }
            fn probe_display(&self) -> Result<(), OverlayError> {
                Ok(())
            }
            fn present_card(
                &mut self,
                _: f32,
                _: &mut dyn FnMut() -> overlay_render::RgbaFrame,
            ) -> Result<(), OverlayReason> {
                Ok(())
            }
            fn set_alpha(&self, _: f32) -> Result<(), OverlayError> {
                Ok(())
            }
            fn hide_overlay(&mut self) -> Result<(), OverlayReason> {
                Ok(())
            }
        }
        struct FakeSession(Arc<SharedFake>);
        impl OverlayBackend for FakeSession {
            type Notification = FakeNotification;
            type Dashboard = FakeDashboard;
            type Error = OverlayError;
            fn create_notification(&self) -> Result<Self::Notification, Self::Error> {
                Ok(FakeNotification)
            }
            fn create_dashboard(&self) -> Result<Self::Dashboard, Self::Error> {
                Ok(FakeDashboard(Arc::clone(&self.0)))
            }
            fn quit_requested(&self) -> bool {
                false
            }
            fn steamvr_process_running(&self) -> Option<bool> {
                Some(true)
            }
        }
        struct FakeRenderer(Arc<SharedFake>);
        impl OverlayRenderer for FakeRenderer {
            fn render_panel(
                &mut self,
                page: &settings_page::SettingsPage,
                _: &[settings_page::HitRegion],
            ) -> overlay_render::RgbaFrame {
                self.0.panel_renders.fetch_add(1, Ordering::SeqCst);
                test_frame_for_page(page)
            }
            fn render_thumbnail(&mut self) -> overlay_render::RgbaFrame {
                overlay_render::RgbaFrame::test_frame(0)
            }
            fn render_notification(&mut self, _: &str, _: &str) -> overlay_render::RgbaFrame {
                overlay_render::RgbaFrame::test_frame(0)
            }
        }

        let shared = Arc::new(SharedFake::default());
        let config = Config {
            overlay_mode: OverlayMode::Native,
            ..Config::default()
        };
        let (_sender, _routing, routes) = Routes::new_with_clock(
            OverlayMode::Native,
            Client::new(),
            Arc::new(AtomicBool::new(false)),
            tokio_clock(),
        );
        let (_placement_tx, placement_rx) =
            watch::channel(settings_page::SettingsValues::from_config(&config));
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (_view_tx, view_rx) = mpsc::unbounded_channel();
        let dashboard = DashboardState::new(&config, cmd_tx, view_rx, Arc::new(Mutex::new(None)));
        let host = HostConfig {
            mode: OverlayMode::Native,
            config,
            placement_updates: placement_rx,
            store_managed: false,
            play_audio: |_, _| false,
        };
        let (stop, stopping) = oneshot::channel();
        let connect_shared = Arc::clone(&shared);
        let task = tokio::spawn(routes.run_native_host(
            host,
            dashboard,
            stopping,
            move || {
                Ok((
                    FakeSession(Arc::clone(&connect_shared)),
                    FakeRenderer(Arc::clone(&connect_shared)),
                ))
            },
            |_, _, _| async {},
        ));

        tokio::task::yield_now().await;
        // Advance almost a full CHECK_INTERVAL while inactive: rapid 11ms polling must NOT run.
        time::advance(CHECK_INTERVAL - Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
        assert_eq!(shared.dashboard_polls.load(Ordering::SeqCst), 0);
        assert_eq!(shared.panel_renders.load(Ordering::SeqCst), 0);
        assert_eq!(shared.panel_uploads.load(Ordering::SeqCst), 0);

        // Crossing CHECK_INTERVAL runs only the 1s light check, still without rendering or uploading the panel.
        time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
        assert_eq!(shared.dashboard_polls.load(Ordering::SeqCst), 1);
        assert_eq!(shared.panel_renders.load(Ordering::SeqCst), 0);
        assert_eq!(shared.panel_uploads.load(Ordering::SeqCst), 0);

        // Activating the dashboard enables rapid DASHBOARD_POLL_INTERVAL ticks on the next wake.
        shared.dashboard_active.store(true, Ordering::SeqCst);
        time::advance(CHECK_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(shared.panel_renders.load(Ordering::SeqCst), 1);
        assert_eq!(shared.panel_uploads.load(Ordering::SeqCst), 1);
        let polls_before = shared.dashboard_polls.load(Ordering::SeqCst);
        time::advance(DASHBOARD_POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert!(shared.dashboard_polls.load(Ordering::SeqCst) > polls_before);

        stop.send(()).unwrap();
        task.await.unwrap();
    }

    #[test]
    fn dashboard_cursor_tracks_moves_hides_on_focus_lost_and_skips_when_hidden() {
        use std::cell::{Cell, RefCell};
        use std::collections::VecDeque;

        struct CursorTrackingSurface {
            active: Cell<bool>,
            events: RefCell<VecDeque<crate::vr::DashboardEvent>>,
            panel_uploads: Cell<usize>,
            cursor_positions: RefCell<Vec<[f32; 2]>>,
            cursor_hides: Cell<usize>,
        }

        impl crate::vr::DashboardEventSource for CursorTrackingSurface {
            fn poll_dashboard_events(
                &mut self,
                mut on_event: impl FnMut(crate::vr::DashboardEvent),
            ) {
                while let Some(event) = self.events.borrow_mut().pop_front() {
                    on_event(event);
                }
            }
        }

        impl DashboardSurface for CursorTrackingSurface {
            fn is_active(&self) -> bool {
                self.active.get()
            }

            fn upload_panel(&self, _frame: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                self.panel_uploads.set(self.panel_uploads.get() + 1);
                Ok(())
            }

            fn upload_thumbnail(
                &self,
                _frame: &overlay_render::RgbaFrame,
            ) -> Result<(), OverlayError> {
                Ok(())
            }

            fn set_cursor_position(&self, position: [f32; 2]) -> Result<(), OverlayError> {
                self.cursor_positions.borrow_mut().push(position);
                Ok(())
            }

            fn hide_cursor(&self) -> Result<(), OverlayError> {
                self.cursor_hides.set(self.cursor_hides.get() + 1);
                Ok(())
            }
        }

        let mut surface = CursorTrackingSurface {
            active: Cell::new(true),
            events: RefCell::new(VecDeque::new()),
            panel_uploads: Cell::new(0),
            cursor_positions: RefCell::new(Vec::new()),
            cursor_hides: Cell::new(0),
        };
        let mut page = settings_page::SettingsPage::from_config(&Config::default());
        let mut regions = overlay_render::dashboard_hit_regions(&page);
        let mut input = settings_page::DashboardInput::default();
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (_view_tx, mut view_rx) = mpsc::unbounded_channel();
        let mut waiting = None;
        let mut last_rendered = None;
        let mut thumb_uploaded = true;
        let mut timing = DashboardUploadTiming::default();

        let dummy_panel =
            |_: &mut (), _: &settings_page::SettingsPage, _: &[settings_page::HitRegion]| {
                overlay_render::RgbaFrame::test_frame(0)
            };
        let dummy_thumb = |_: &mut ()| overlay_render::render_dashboard_thumbnail(None);

        // Initial active step with no pointer yet hides cursor and uploads initial panel once.
        step_dashboard_with(
            &mut surface,
            &mut page,
            &mut input,
            &mut regions,
            &cmd_tx,
            &mut view_rx,
            &mut waiting,
            &mut last_rendered,
            &mut thumb_uploaded,
            &mut timing,
            &mut (),
            dummy_panel,
            dummy_thumb,
        );
        assert_eq!(surface.panel_uploads.get(), 1);
        assert!(surface.cursor_positions.borrow().is_empty());
        assert_eq!(surface.cursor_hides.get(), 1);

        // Multiple Move events inside the focused card coalesce to the latest position and
        // trigger ZERO panel uploads.
        let card_rect = regions
            .iter()
            .find(|r| r.item == page.focused())
            .expect("focused item region")
            .rect;
        for i in 0..5 {
            surface
                .events
                .borrow_mut()
                .push_back(crate::vr::DashboardEvent::Move {
                    position: [card_rect.x + 10.0 + i as f32, card_rect.y + 10.0],
                    cursor: 0,
                });
        }
        step_dashboard_with(
            &mut surface,
            &mut page,
            &mut input,
            &mut regions,
            &cmd_tx,
            &mut view_rx,
            &mut waiting,
            &mut last_rendered,
            &mut thumb_uploaded,
            &mut timing,
            &mut (),
            dummy_panel,
            dummy_thumb,
        );
        assert_eq!(surface.panel_uploads.get(), 1);
        assert_eq!(
            *surface.cursor_positions.borrow(),
            vec![[card_rect.x + 14.0, card_rect.y + 10.0]]
        );

        // FocusLost clears cursor position and hides the dot without uploading the panel.
        surface
            .events
            .borrow_mut()
            .push_back(crate::vr::DashboardEvent::FocusLost);
        step_dashboard_with(
            &mut surface,
            &mut page,
            &mut input,
            &mut regions,
            &cmd_tx,
            &mut view_rx,
            &mut waiting,
            &mut last_rendered,
            &mut thumb_uploaded,
            &mut timing,
            &mut (),
            dummy_panel,
            dummy_thumb,
        );
        assert_eq!(surface.panel_uploads.get(), 1);
        assert_eq!(surface.cursor_hides.get(), 2);

        // Move arriving while Dashboard is hidden (Hidden event or !is_active) never updates cursor.
        surface
            .events
            .borrow_mut()
            .push_back(crate::vr::DashboardEvent::Move {
                position: [200.0, 200.0],
                cursor: 0,
            });
        surface
            .events
            .borrow_mut()
            .push_back(crate::vr::DashboardEvent::Hidden);
        step_dashboard_with(
            &mut surface,
            &mut page,
            &mut input,
            &mut regions,
            &cmd_tx,
            &mut view_rx,
            &mut waiting,
            &mut last_rendered,
            &mut thumb_uploaded,
            &mut timing,
            &mut (),
            dummy_panel,
            dummy_thumb,
        );
        assert_eq!(surface.cursor_positions.borrow().len(), 1);
        assert_eq!(surface.cursor_hides.get(), 3);

        surface.active.set(false);
        surface
            .events
            .borrow_mut()
            .push_back(crate::vr::DashboardEvent::Shown);
        surface
            .events
            .borrow_mut()
            .push_back(crate::vr::DashboardEvent::Move {
                position: [300.0, 300.0],
                cursor: 0,
            });
        step_dashboard_with(
            &mut surface,
            &mut page,
            &mut input,
            &mut regions,
            &cmd_tx,
            &mut view_rx,
            &mut waiting,
            &mut last_rendered,
            &mut thumb_uploaded,
            &mut timing,
            &mut (),
            dummy_panel,
            dummy_thumb,
        );
        assert_eq!(surface.cursor_positions.borrow().len(), 1);
        assert_eq!(surface.cursor_hides.get(), 4);
    }

    #[test]
    fn dashboard_synthetic_move_stream_measures_uploads_and_render_distribution() {
        use std::cell::{Cell, RefCell};
        use std::collections::VecDeque;

        struct BenchSurface {
            events: RefCell<VecDeque<crate::vr::DashboardEvent>>,
            panel_uploads: Cell<usize>,
            panel_bytes: Cell<usize>,
            panel_dirty_bytes: Cell<usize>,
            cursor_updates: Cell<usize>,
            cursor_hides: Cell<usize>,
        }

        impl crate::vr::DashboardEventSource for BenchSurface {
            fn poll_dashboard_events(
                &mut self,
                mut on_event: impl FnMut(crate::vr::DashboardEvent),
            ) {
                while let Some(event) = self.events.borrow_mut().pop_front() {
                    on_event(event);
                }
            }
        }

        impl DashboardSurface for BenchSurface {
            fn is_active(&self) -> bool {
                true
            }

            fn upload_panel(&self, frame: &overlay_render::RgbaFrame) -> Result<(), OverlayError> {
                self.panel_uploads.set(self.panel_uploads.get() + 1);
                self.panel_bytes
                    .set(self.panel_bytes.get() + frame.pixels().len());
                let bytes = if frame.damage().is_empty() {
                    frame.pixels().len()
                } else {
                    frame
                        .damage()
                        .iter()
                        .map(|r| {
                            let left = r.x.floor().max(0.0) as usize;
                            let top = r.y.floor().max(0.0) as usize;
                            let right =
                                (r.x + r.width).ceil().clamp(0.0, frame.width() as f32) as usize;
                            let bottom =
                                (r.y + r.height).ceil().clamp(0.0, frame.height() as f32) as usize;
                            right.saturating_sub(left) * bottom.saturating_sub(top) * 4
                        })
                        .sum()
                };
                self.panel_dirty_bytes
                    .set(self.panel_dirty_bytes.get() + bytes);
                Ok(())
            }

            fn upload_thumbnail(
                &self,
                _frame: &overlay_render::RgbaFrame,
            ) -> Result<(), OverlayError> {
                Ok(())
            }

            fn set_cursor_position(&self, _position: [f32; 2]) -> Result<(), OverlayError> {
                self.cursor_updates.set(self.cursor_updates.get() + 1);
                Ok(())
            }

            fn hide_cursor(&self) -> Result<(), OverlayError> {
                self.cursor_hides.set(self.cursor_hides.get() + 1);
                Ok(())
            }
        }

        let mut surface = BenchSurface {
            events: RefCell::new(VecDeque::new()),
            panel_uploads: Cell::new(0),
            panel_bytes: Cell::new(0),
            panel_dirty_bytes: Cell::new(0),
            cursor_updates: Cell::new(0),
            cursor_hides: Cell::new(0),
        };
        let mut page = settings_page::SettingsPage::from_config(&Config::default());
        let mut regions = overlay_render::dashboard_hit_regions(&page);
        let mut input = settings_page::DashboardInput::default();
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (_view_tx, mut view_rx) = mpsc::unbounded_channel();
        let mut waiting = None;
        let mut last_rendered = None;
        let mut thumb_uploaded = true;
        let mut timing = DashboardUploadTiming::default();

        let mut fonts = overlay_render::OverlayFonts::load_windows().ok();
        let mut render_times_us: Vec<u128> = Vec::new();

        let mut run_step = |surface: &mut BenchSurface,
                            page: &mut settings_page::SettingsPage,
                            input: &mut settings_page::DashboardInput,
                            regions: &mut Vec<settings_page::HitRegion>,
                            waiting: &mut Option<std::time::Instant>,
                            last_rendered: &mut Option<settings_page::SettingsPage>,
                            thumb_uploaded: &mut bool,
                            timing: &mut DashboardUploadTiming,
                            fonts: &mut Option<overlay_render::OverlayFonts>,
                            render_times_us: &mut Vec<u128>| {
            step_dashboard_with_panel(
                surface,
                page,
                input,
                regions,
                &cmd_tx,
                &mut view_rx,
                waiting,
                last_rendered,
                thumb_uploaded,
                timing,
                fonts,
                |fonts, page, regions, use_frame| {
                    let started = std::time::Instant::now();
                    if let Some(f) = fonts.as_mut() {
                        let frame = f.render_settings_page_cached(page, regions);
                        render_times_us.push(started.elapsed().as_micros());
                        use_frame(frame);
                    } else {
                        let frame = overlay_render::render_settings_page(page, regions);
                        render_times_us.push(started.elapsed().as_micros());
                        use_frame(&frame);
                    }
                },
                |_| overlay_render::render_dashboard_thumbnail(None),
            );
        };

        // Initial render + upload.
        run_step(
            &mut surface,
            &mut page,
            &mut input,
            &mut regions,
            &mut waiting,
            &mut last_rendered,
            &mut thumb_uploaded,
            &mut timing,
            &mut fonts,
            &mut render_times_us,
        );
        assert_eq!(surface.panel_uploads.get(), 1);
        let initial_render_us = render_times_us[0];

        // Phase 1: 50 intra-card Move events (hover jitter inside the currently focused card).
        let focused_rect = regions
            .iter()
            .find(|r| r.item == page.focused())
            .expect("focused region")
            .rect;
        for i in 0..50 {
            let x = focused_rect.x + 8.0 + (i % 20) as f32;
            let y = focused_rect.y + 8.0 + (i / 20) as f32 * 4.0;
            surface
                .events
                .borrow_mut()
                .push_back(crate::vr::DashboardEvent::Move {
                    position: [x, y],
                    cursor: 0,
                });
            run_step(
                &mut surface,
                &mut page,
                &mut input,
                &mut regions,
                &mut waiting,
                &mut last_rendered,
                &mut thumb_uploaded,
                &mut timing,
                &mut fonts,
                &mut render_times_us,
            );
        }
        assert_eq!(
            surface.panel_uploads.get(),
            1,
            "intra-card Moves must trigger 0 Raw uploads"
        );
        assert_eq!(surface.cursor_updates.get(), 50);

        // Phase 2: 50 cross-card sweep Move events cycling through distinct item cards.
        let mut distinct_centers: Vec<[f32; 2]> = Vec::new();
        let mut seen_items = Vec::new();
        for r in &regions {
            if !matches!(r.part, settings_page::HitPart::SelectTab(_))
                && !seen_items.contains(&r.item)
            {
                seen_items.push(r.item);
                distinct_centers.push([
                    r.rect.x + r.rect.width * 0.5,
                    r.rect.y + r.rect.height * 0.5,
                ]);
            }
        }
        assert!(distinct_centers.len() >= 4);
        let uploads_before_sweep = surface.panel_uploads.get();
        let mut expected_focus_changes = 0usize;
        for i in 0..50 {
            let target_idx = (i / 5) % distinct_centers.len();
            let base = distinct_centers[target_idx];
            let pos = [base[0] + (i % 5) as f32, base[1]];
            let prev_focus = page.focused();
            surface
                .events
                .borrow_mut()
                .push_back(crate::vr::DashboardEvent::Move {
                    position: pos,
                    cursor: 0,
                });
            run_step(
                &mut surface,
                &mut page,
                &mut input,
                &mut regions,
                &mut waiting,
                &mut last_rendered,
                &mut thumb_uploaded,
                &mut timing,
                &mut fonts,
                &mut render_times_us,
            );
            if page.focused() != prev_focus {
                expected_focus_changes += 1;
            }
        }
        // End with FocusLost.
        surface
            .events
            .borrow_mut()
            .push_back(crate::vr::DashboardEvent::FocusLost);
        run_step(
            &mut surface,
            &mut page,
            &mut input,
            &mut regions,
            &mut waiting,
            &mut last_rendered,
            &mut thumb_uploaded,
            &mut timing,
            &mut fonts,
            &mut render_times_us,
        );

        let sweep_uploads = surface.panel_uploads.get() - uploads_before_sweep;
        assert_eq!(sweep_uploads, expected_focus_changes);
        assert!(expected_focus_changes > 0);
        assert_eq!(surface.cursor_updates.get(), 100);
        assert_eq!(surface.cursor_hides.get(), 2);
        assert_eq!(
            surface.panel_bytes.get(),
            surface.panel_uploads.get() * 1280 * 800 * 4
        );

        let mut focus_times = render_times_us[1..].to_vec();
        focus_times.sort_unstable();
        let pct = |xs: &[u128], p: usize| -> u128 {
            if xs.is_empty() {
                return 0;
            }
            let idx = ((p * (xs.len() - 1)) + 50) / 100;
            xs[idx.min(xs.len() - 1)]
        };
        let mean = if focus_times.is_empty() {
            0.0
        } else {
            focus_times.iter().sum::<u128>() as f64 / focus_times.len() as f64
        };
        let stats = fonts
            .as_ref()
            .map(overlay_render::OverlayFonts::dashboard_render_stats);
        eprintln!(
            "SYNTHETIC_BENCH fonts_loaded={} total_moves=100 intra_card_moves=50 intra_card_uploads=0 sweep_moves=50 sweep_focus_changes={} total_uploads={} total_bytes={} simulated_dirty_bytes={} initial_base_render_us={} focus_render_n={} focus_render_min_us={} focus_render_p50_us={} focus_render_mean_us={:.1} focus_render_p95_us={} focus_render_max_us={} cache_stats={:?}",
            fonts.is_some(),
            expected_focus_changes,
            surface.panel_uploads.get(),
            surface.panel_bytes.get(),
            surface.panel_dirty_bytes.get(),
            initial_render_us,
            focus_times.len(),
            focus_times.first().copied().unwrap_or(0),
            pct(&focus_times, 50),
            mean,
            pct(&focus_times, 95),
            focus_times.last().copied().unwrap_or(0),
            stats
        );
    }
}

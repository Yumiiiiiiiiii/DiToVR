//! XSOverlay recovery is based on process observations. An intentional exit
//! cannot reliably be distinguished from a crash. Pause before closing it.

use crate::system::{vr_process_snapshot, VrProcessSnapshot};
use serde::Serialize;
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::{self, MissedTickBehavior},
};

pub const RECOVERY_LIMITATION: &str =
    "XSOverlay の手動終了と異常終了は区別できません。手動で終了する前に自動復旧を一時停止してください。";

const POLL_INTERVAL: Duration = Duration::from_secs(3);
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_GRACE: Duration = Duration::from_secs(20);
const STABLE_PERIOD: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryPolicy {
    #[serde(skip)]
    pub generation: u64,
    pub enabled: bool,
    pub only_while_steamvr: bool,
    pub restart_delay: Duration,
    pub max_restarts: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Observation {
    pub steamvr: bool,
    pub xsoverlay: bool,
    pub now: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Pause,
    Resume,
    RestartNow,
}

#[derive(Clone, Copy)]
enum LaunchRequest {
    Manual,
    Automatic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryState {
    Disabled,
    Idle,
    Watching,
    Starting,
    Backoff,
    Exhausted,
    Paused,
    WaitingSteamVr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryStatus {
    pub state: RecoveryState,
    pub restarts: u32,
    pub next_attempt_in: Option<Duration>,
}

#[derive(Clone, Copy)]
enum Phase {
    Idle,
    Watching(Option<Instant>),
    Starting(Instant),
    Backoff(Instant),
    Exhausted(Instant),
    WaitingSteamVr,
}

/// State transitions use only the timestamps and process observations supplied
/// by the caller. Report a failed launch request with [Self::launch_failed].
pub struct Supervisor {
    policy: RecoveryPolicy,
    phase: Phase,
    paused: bool,
    steamvr: Option<bool>,
    seen_overlay: bool,
    restarts: u32,
    failures: u32,
    restart_requested: bool,
}

impl Supervisor {
    pub fn new(policy: RecoveryPolicy) -> Self {
        Self {
            policy,
            phase: Phase::Idle,
            paused: false,
            steamvr: None,
            seen_overlay: false,
            restarts: 0,
            failures: 0,
            restart_requested: false,
        }
    }

    pub fn set_policy(&mut self, policy: RecoveryPolicy, now: Instant) {
        let reset = self.policy.generation != policy.generation;
        self.policy = policy;
        if reset || !policy.enabled {
            self.paused = false;
            self.seen_overlay = false;
            self.steamvr = None;
            self.restart_requested = false;
            self.reset_attempts();
            // Keep an in-flight startup's grace window if quickly re-enabled.
            if !matches!(self.phase, Phase::Starting(until) if now < until) {
                self.phase = Phase::Idle;
            }
        } else if self.steamvr == Some(false) && self.steamvr_required() {
            self.wait_for_steamvr();
        } else if !policy.only_while_steamvr && matches!(self.phase, Phase::WaitingSteamVr) {
            self.phase = Phase::Idle;
        } else if let Phase::Backoff(since) | Phase::Exhausted(since) = self.phase {
            self.schedule_retry(since);
        }
    }

    fn observe(&mut self, observation: Option<Observation>) -> Option<LaunchRequest> {
        let manual = std::mem::take(&mut self.restart_requested);
        if !self.is_active() {
            return None;
        }
        let Observation {
            steamvr,
            xsoverlay,
            now,
        } = match observation {
            Some(observation) => observation,
            None => {
                self.break_stability();
                return None;
            }
        };
        let steamvr_stopped = self.steamvr.replace(steamvr) == Some(true) && !steamvr;
        if steamvr_stopped || self.steamvr_required() {
            self.wait_for_steamvr();
            return None;
        }
        if xsoverlay {
            self.seen_overlay = true;
            if let Phase::Watching(Some(since)) = self.phase {
                if now.saturating_duration_since(since) >= STABLE_PERIOD {
                    self.reset_attempts();
                }
            } else {
                self.phase = Phase::Watching(Some(now));
            }
            return None;
        }
        match self.phase {
            Phase::WaitingSteamVr => self.phase = Phase::Idle,
            Phase::Watching(_) => self.schedule_retry(now),
            Phase::Starting(until) if now >= until => self.launch_failed(now),
            Phase::Starting(_) => return None,
            _ => {}
        }
        if manual {
            return Some(LaunchRequest::Manual);
        }
        match self.phase {
            Phase::Backoff(since) if self.backoff_remaining(since, now).is_zero() => {
                Some(LaunchRequest::Automatic)
            }
            _ => None,
        }
    }

    fn command(&mut self, command: Command, now: Instant) {
        if !self.policy.enabled {
            return;
        }
        match command {
            Command::Pause => {
                self.paused = true;
                self.restart_requested = false;
                self.break_stability();
            }
            Command::Resume if self.paused || matches!(self.phase, Phase::Exhausted(_)) => {
                self.paused = false;
                if matches!(self.phase, Phase::Starting(_)) {
                    // Rearm the attempt budget while retaining the failure history
                    // and letting a fresh observation resolve this startup.
                    self.restarts = 0;
                    return;
                }
                self.reset_attempts();
                if self.steamvr == Some(false) && self.steamvr_required() {
                    self.wait_for_steamvr();
                } else {
                    match self.phase {
                        Phase::Watching(_) => {}
                        _ => self.schedule_retry(now),
                    }
                }
            }
            Command::RestartNow if !self.paused && !matches!(self.phase, Phase::Starting(_)) => {
                self.restart_requested = true;
            }
            _ => {}
        }
    }

    pub fn launch_failed(&mut self, now: Instant) {
        if self.policy.enabled && matches!(self.phase, Phase::Starting(_)) {
            self.failures = self.failures.saturating_add(1);
            self.schedule_retry(now);
        }
    }

    pub fn status(&self, now: Instant) -> RecoveryStatus {
        let state = if !self.policy.enabled {
            RecoveryState::Disabled
        } else if self.paused {
            RecoveryState::Paused
        } else {
            match self.phase {
                Phase::Idle => RecoveryState::Idle,
                Phase::Watching(_) => RecoveryState::Watching,
                Phase::Starting(_) => RecoveryState::Starting,
                Phase::Backoff(_) => RecoveryState::Backoff,
                Phase::Exhausted(_) => RecoveryState::Exhausted,
                Phase::WaitingSteamVr => RecoveryState::WaitingSteamVr,
            }
        };
        let next_attempt_in = match (state, self.phase) {
            (RecoveryState::Backoff, Phase::Backoff(since)) => {
                Some(self.backoff_remaining(since, now))
            }
            _ => None,
        };
        RecoveryStatus {
            state,
            restarts: self.restarts,
            next_attempt_in,
        }
    }

    fn is_active(&self) -> bool {
        self.policy.enabled && !self.paused
    }

    fn steamvr_required(&self) -> bool {
        self.policy.only_while_steamvr && self.steamvr != Some(true)
    }

    fn break_stability(&mut self) {
        if matches!(self.phase, Phase::Watching(_)) {
            self.phase = Phase::Watching(None);
        }
    }

    fn reset_attempts(&mut self) {
        self.restarts = 0;
        self.failures = 0;
    }

    fn wait_for_steamvr(&mut self) {
        self.phase = Phase::WaitingSteamVr;
        self.seen_overlay = false;
        self.reset_attempts();
    }

    fn schedule_retry(&mut self, since: Instant) {
        self.phase = if !self.seen_overlay {
            // A manual launch before discovery is a single attempt.
            self.reset_attempts();
            Phase::Idle
        } else if self.restarts >= self.policy.max_restarts {
            Phase::Exhausted(since)
        } else {
            Phase::Backoff(since)
        };
    }

    fn backoff_remaining(&self, since: Instant, now: Instant) -> Duration {
        let multiplier = 1u32.checked_shl(self.failures).unwrap_or(u32::MAX);
        self.policy
            .restart_delay
            .saturating_mul(multiplier)
            .min(MAX_BACKOFF)
            .saturating_sub(now.saturating_duration_since(since))
    }

    fn launch_started(&mut self, request: LaunchRequest, now: Instant) {
        if matches!(request, LaunchRequest::Manual) {
            self.reset_attempts();
        }
        self.restarts = self.restarts.saturating_add(1);
        self.phase = Phase::Starting(now + STARTUP_GRACE);
    }
}

pub trait ProcessProbe: Send + Sync + 'static {
    /// Returns None if the process list could not be read.
    fn snapshot(&self) -> Option<VrProcessSnapshot>;
}

pub struct SystemProbe;

impl ProcessProbe for SystemProbe {
    fn snapshot(&self) -> Option<VrProcessSnapshot> {
        vr_process_snapshot()
    }
}

pub trait XsOverlayLauncher: Send + Sync + 'static {
    fn launch(&self) -> io::Result<()>;
}

pub struct SteamLauncher;

impl XsOverlayLauncher for SteamLauncher {
    fn launch(&self) -> io::Result<()> {
        if cfg!(test) {
            return Err(io::Error::other("Steam launch is disabled in unit tests"));
        }
        use std::ptr::null;
        use windows_sys::Win32::Foundation::RPC_E_CHANGED_MODE;
        use windows_sys::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        };
        use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

        // An earlier native call can outlive its deadline or its supervisor.
        static LAUNCH: Mutex<()> = Mutex::new(());
        let _launch = match LAUNCH.try_lock() {
            Ok(lock) => lock,
            Err(std::sync::TryLockError::Poisoned(error)) => {
                eprintln!("Recovering poisoned Steam launch lock");
                LAUNCH.clear_poison();
                error.into_inner()
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(io::Error::other("a Steam launch is already in progress"));
            }
        };

        struct ComApartment;
        impl Drop for ComApartment {
            fn drop(&mut self) {
                // SAFETY: This guard is created only after successful initialization
                // and is dropped on the same thread.
                unsafe { CoUninitialize() };
            }
        }

        // SAFETY: The reserved argument is null and the flags request STA.
        let apartment = unsafe {
            CoInitializeEx(
                null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        if apartment < 0 && apartment != RPC_E_CHANGED_MODE {
            return Err(io::Error::other(format!(
                "CoInitializeEx returned {apartment:#x}"
            )));
        }
        // Both S_OK and S_FALSE require cleanup. A different existing mode does not.
        let _apartment = if apartment >= 0 {
            Some(ComApartment)
        } else {
            None
        };
        let open = [b'o' as u16, b'p' as u16, b'e' as u16, b'n' as u16, 0];
        let url: Vec<_> = "steam://rungameid/1173510"
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: The fixed verb and URL are NUL-terminated. No optional arguments
        // or window handle are supplied.
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                open.as_ptr(),
                url.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if result > 32 {
            Ok(())
        } else {
            Err(io::Error::other(format!("ShellExecuteW returned {result}")))
        }
    }
}

struct PendingLaunch {
    request: LaunchRequest,
    generation: u64,
    deadline: time::Instant,
    pause_generation: watch::Receiver<bool>,
    claimed: Arc<AtomicBool>,
    result: oneshot::Receiver<Option<io::Result<()>>>,
}

impl PendingLaunch {
    fn retry_manual(&self) -> bool {
        matches!(self.request, LaunchRequest::Manual)
            && matches!(self.pause_generation.has_changed(), Ok(false))
    }
}

impl Drop for PendingLaunch {
    fn drop(&mut self) {
        self.claimed.store(true, Ordering::Relaxed);
    }
}

fn cancel_queued_launch(pending: &mut Option<PendingLaunch>) -> Option<PendingLaunch> {
    if pending
        .as_ref()
        .is_some_and(|launch| !launch.claimed.swap(true, Ordering::Relaxed))
    {
        pending.take()
    } else {
        None
    }
}

/// Polls only while enabled and unpaused. Closing the policy sender stops the
/// task and cancels queued launches. Native calls already admitted may finish later.
pub async fn run(
    config_rx: watch::Receiver<RecoveryPolicy>,
    pause_rx: watch::Receiver<bool>,
    restart_rx: mpsc::Receiver<RestartRequest>,
    status_tx: watch::Sender<RecoveryStatus>,
    probe: impl ProcessProbe,
    launcher: impl XsOverlayLauncher,
) {
    run_routed(
        config_rx, pause_rx, restart_rx, status_tx, probe, launcher, None,
    )
    .await;
}

/// A manually requested restart belongs to the route and pause state that accepted it.
pub struct RestartRequest {
    pause: watch::Receiver<bool>,
    route: Option<Arc<AtomicBool>>,
}

impl RestartRequest {
    pub fn capture(
        pause: watch::Receiver<bool>,
        routing: Option<&super::routing::OverlayRouting>,
    ) -> Option<Self> {
        let route = match routing {
            Some(routing) => Some(routing.xsoverlay_session()?),
            None => None,
        };
        Some(Self { pause, route })
    }

    fn is_current(&self, route: Option<&Arc<AtomicBool>>) -> bool {
        matches!(self.pause.has_changed(), Ok(false))
            && match (self.route.as_ref(), route) {
                (Some(old), Some(current)) => Arc::ptr_eq(old, current),
                (None, None) => true,
                _ => false,
            }
    }
}

/// Run recovery only during an XSOverlay selection. Route changes discard observations
/// and pending launches, while retaining the current user configuration and pause state.
pub async fn run_routed(
    mut config_rx: watch::Receiver<RecoveryPolicy>,
    pause_rx: watch::Receiver<bool>,
    mut restart_rx: mpsc::Receiver<RestartRequest>,
    status_tx: watch::Sender<RecoveryStatus>,
    probe: impl ProcessProbe,
    launcher: impl XsOverlayLauncher,
    routing: Option<super::routing::OverlayRouting>,
) {
    let probe = Arc::new(probe);
    let launcher = Arc::new(launcher);
    let Some(mut routing) = routing else {
        return run_selected(
            config_rx,
            pause_rx,
            &mut restart_rx,
            status_tx,
            probe,
            launcher,
            None,
        )
        .await;
    };
    loop {
        let session = tokio::select! {
            session = routing.wait_for_xsoverlay() => {
                let Some(session) = session else { break };
                session
            }
            changed = config_rx.changed() => {
                if changed.is_err() { break; }
                continue;
            }
            _ = status_tx.closed() => break,
        };
        let launch_routing = (routing.clone(), session.clone());
        tokio::select! {
            biased;
            _ = routing.wait_for_xsoverlay_end(&session) => {}
            _ = run_selected(config_rx.clone(), pause_rx.clone(), &mut restart_rx,
                status_tx.clone(), probe.clone(), launcher.clone(), Some(launch_routing)) => break,
        }
        status_tx.send_replace(RecoveryStatus {
            state: RecoveryState::Disabled,
            restarts: 0,
            next_attempt_in: None,
        });
    }
}

async fn run_selected(
    mut config_rx: watch::Receiver<RecoveryPolicy>,
    mut pause_rx: watch::Receiver<bool>,
    restart_rx: &mut mpsc::Receiver<RestartRequest>,
    status_tx: watch::Sender<RecoveryStatus>,
    probe: Arc<impl ProcessProbe>,
    launcher: Arc<impl XsOverlayLauncher>,
    routing: Option<(super::routing::OverlayRouting, Arc<AtomicBool>)>,
) {
    let mut supervisor = Supervisor::new(*config_rx.borrow_and_update());
    supervisor.paused = *pause_rx.borrow_and_update() && supervisor.policy.enabled;
    let mut tick = time::interval(POLL_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut worker = JoinSet::<Option<VrProcessSnapshot>>::new();
    let mut pending: Option<PendingLaunch> = None;
    let mut discard_snapshot = false;
    let now = || time::Instant::now().into_std();
    loop {
        let mut status = supervisor.status(now());
        if supervisor.is_active()
            && pending
                .as_ref()
                .is_some_and(|launch| launch.generation == supervisor.policy.generation)
        {
            status.state = RecoveryState::Starting;
            status.next_attempt_in = None;
        }
        status_tx.send_if_modified(|previous| {
            if *previous == status {
                false
            } else {
                *previous = status;
                true
            }
        });
        if config_rx.has_changed().is_err() || restart_rx.is_closed() || status_tx.is_closed() {
            break;
        }
        let was_active = supervisor.is_active();
        let request = tokio::select! {
            biased;
            changed = config_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let policy = *config_rx.borrow_and_update();
                let reset = policy.generation != supervisor.policy.generation;
                supervisor.set_policy(policy, now());
                if reset {
                    discard_snapshot = !worker.is_empty();
                    worker.abort_all();
                    tick.reset_immediately();
                }
                if let Some(launch) = cancel_queued_launch(&mut pending) {
                    if !reset && launch.retry_manual() {
                        supervisor.command(Command::RestartNow, now());
                    }
                    tick.reset_immediately();
                }
                None
            }
            changed = pause_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                supervisor.restart_requested = false;
                let command = if *pause_rx.borrow_and_update() {
                    Command::Pause
                } else {
                    Command::Resume
                };
                supervisor.command(command, now());
                if cancel_queued_launch(&mut pending).is_some() {
                    tick.reset_immediately();
                }
                None
            }
            restart = restart_rx.recv() => {
                let Some(request) = restart else { break };
                if pending.is_some() || !request.is_current(routing.as_ref().map(|(_, session)| session)) {
                    continue;
                }
                supervisor.command(Command::RestartNow, now());
                if supervisor.restart_requested {
                    // An earlier probe may have captured its snapshot before the request.
                    discard_snapshot = !worker.is_empty();
                    tick.reset_immediately();
                }
                None
            }
            _ = status_tx.closed() => break,
            result = async {
                let launch = pending.as_mut().expect("pending launch");
                time::timeout_at(launch.deadline, &mut launch.result).await
            }, if pending.is_some() => {
                let launch = pending.take().expect("pending launch");
                if launch.generation != supervisor.policy.generation {
                    continue;
                }
                let result = match result {
                    Ok(Ok(result)) => result,
                    Ok(Err(error)) if launch.claimed.load(Ordering::Relaxed) => {
                        Some(Err(io::Error::other(error)))
                    }
                    Ok(Err(_)) => None,
                    Err(error) if launch.claimed.swap(true, Ordering::Relaxed) => {
                        Some(Err(io::Error::new(io::ErrorKind::TimedOut, error)))
                    }
                    Err(_) => None,
                };
                match result {
                    None => {
                        if launch.retry_manual() {
                            supervisor.command(Command::RestartNow, now());
                        }
                        tick.reset_immediately();
                    }
                    Some(result) if supervisor.policy.enabled => {
                        supervisor.launch_started(launch.request, now());
                        if let Err(error) = result {
                            eprintln!("XSOverlay launch did not complete successfully: {error}");
                            supervisor.launch_failed(now());
                        }
                    }
                    Some(_) => {}
                }
                None
            }
            result = worker.join_next(), if !worker.is_empty() => {
                let discarded = std::mem::take(&mut discard_snapshot);
                match result {
                    Some(Ok(snapshot)) if !discarded => {
                        supervisor.observe(snapshot.map(|snapshot| Observation {
                            steamvr: snapshot.steamvr, xsoverlay: snapshot.xsoverlay, now: now(),
                        }))
                    }
                    Some(Err(error)) if !error.is_cancelled() => {
                        eprintln!("XSOverlay の監視処理に失敗しました: {error}");
                        supervisor.observe(None)
                    }
                    _ => None,
                }
            }
            _ = tick.tick(), if was_active && worker.is_empty() && pending.is_none() => {
                let probe = probe.clone();
                worker.spawn_blocking(move || probe.snapshot());
                None
            }
        };
        if was_active && !supervisor.is_active() {
            discard_snapshot = !worker.is_empty();
            worker.abort_all();
        } else if !was_active && supervisor.is_active() {
            tick.reset_immediately();
        }

        if let Some(request) = request {
            let launcher = launcher.clone();
            let routing = routing.clone();
            let generation = config_rx.clone();
            let pause_generation = pause_rx.clone();
            let worker_pause = pause_generation.clone();
            let deadline = time::Instant::now() + LAUNCH_TIMEOUT;
            let native_deadline = Instant::now() + LAUNCH_TIMEOUT;
            let (reply, result) = oneshot::channel();
            let claimed = Arc::new(AtomicBool::new(false));
            let worker_claimed = claimed.clone();
            // Tokio waits for running blocking tasks when its runtime drops.
            // Keep the native call on a separate thread so it cannot hold up exit.
            let spawned = spawn_launch_worker(
                &mut supervisor,
                request,
                now(),
                |task| {
                    std::thread::Builder::new()
                        .name("xsoverlay-launch".into())
                        .spawn(task)
                        .map(|_| ())
                },
                move || {
                    let result =
                        launch_if_current(&generation, &worker_pause, launcher.as_ref(), || {
                            let claim = || {
                                Instant::now() < native_deadline
                                    && !worker_claimed.swap(true, Ordering::Relaxed)
                            };
                            routing.as_ref().map_or_else(claim, |(route, session)| {
                                route.with_xsoverlay_selected(session, claim)
                            })
                        });
                    // A late result can already be in the channel when polled.
                    let result = if result.is_some() && Instant::now() >= native_deadline {
                        Some(Err(io::ErrorKind::TimedOut.into()))
                    } else {
                        result
                    };
                    let _ = reply.send(result);
                },
            );
            if let Err(error) = spawned {
                eprintln!("Could not start the XSOverlay launch worker: {error}");
                continue;
            }
            pending = Some(PendingLaunch {
                request,
                generation: supervisor.policy.generation,
                deadline,
                pause_generation,
                claimed,
                result,
            });
        }
    }
}

fn spawn_launch_worker(
    supervisor: &mut Supervisor,
    request: LaunchRequest,
    now: Instant,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>,
    task: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    let result = spawn(Box::new(task));
    if result.is_err() {
        supervisor.launch_started(request, now);
        supervisor.launch_failed(now);
    }
    result
}

fn launch_if_current(
    generation: &watch::Receiver<RecoveryPolicy>,
    pause_generation: &watch::Receiver<bool>,
    launcher: &impl XsOverlayLauncher,
    claim: impl FnOnce() -> bool,
) -> Option<io::Result<()>> {
    let admitted = {
        // Keep both watch versions unchanged through admission, then release
        // the read locks before entering the native launcher.
        let policy = generation.borrow();
        let paused = pause_generation.borrow();
        policy.enabled
            && !*paused
            && matches!(generation.has_changed(), Ok(false))
            && matches!(pause_generation.has_changed(), Ok(false))
            && claim()
    };
    if !admitted {
        return None;
    }
    Some(launcher.launch())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Action {
        None,
        Launch,
    }

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    fn policy() -> RecoveryPolicy {
        RecoveryPolicy {
            generation: 0,
            enabled: true,
            only_while_steamvr: true,
            restart_delay: Duration::from_secs(10),
            max_restarts: 3,
        }
    }

    struct Scenario {
        supervisor: Supervisor,
        start: Instant,
    }

    impl Scenario {
        fn new(policy: RecoveryPolicy) -> Self {
            Self {
                supervisor: Supervisor::new(policy),
                start: Instant::now(),
            }
        }

        fn at(&self, seconds: u64) -> Instant {
            self.start + Duration::from_secs(seconds)
        }

        fn observe(&mut self, seconds: u64, steamvr: bool, xsoverlay: bool) -> Action {
            let now = self.at(seconds);
            let request = self.supervisor.observe(Some(Observation {
                steamvr,
                xsoverlay,
                now,
            }));
            if let Some(request) = request {
                self.supervisor.launch_started(request, now);
                Action::Launch
            } else {
                Action::None
            }
        }

        fn command(&mut self, seconds: u64, command: Command) -> Action {
            self.supervisor.command(command, self.at(seconds));
            Action::None
        }

        fn configure(&mut self, seconds: u64, policy: RecoveryPolicy) {
            self.supervisor.set_policy(policy, self.at(seconds));
        }

        fn status(&self, seconds: u64) -> RecoveryStatus {
            self.supervisor.status(self.at(seconds))
        }
    }

    #[test]
    fn worker_spawn_failure_uses_backoff_and_attempt_limit_for_manual_and_automatic() {
        let mut s = Scenario::new(RecoveryPolicy {
            max_restarts: 2,
            ..policy()
        });
        assert_eq!(s.observe(0, true, true), Action::None);
        s.command(1, Command::RestartNow);
        let request = s
            .supervisor
            .observe(Some(Observation {
                steamvr: true,
                xsoverlay: false,
                now: s.at(1),
            }))
            .unwrap();
        let at = s.at(1);
        assert!(spawn_launch_worker(
            &mut s.supervisor,
            request,
            at,
            |_| Err(io::Error::other("injected spawn failure")),
            || {}
        )
        .is_err());
        assert_eq!(s.status(1).state, RecoveryState::Backoff);
        assert_eq!(s.status(1).next_attempt_in, Some(Duration::from_secs(20)));
        assert_eq!(s.observe(2, true, false), Action::None);
        let request = s
            .supervisor
            .observe(Some(Observation {
                steamvr: true,
                xsoverlay: false,
                now: s.at(21),
            }))
            .unwrap();
        let at = s.at(21);
        assert!(spawn_launch_worker(
            &mut s.supervisor,
            request,
            at,
            |_| Err(io::Error::other("injected spawn failure")),
            || {}
        )
        .is_err());
        assert_eq!(s.status(21).state, RecoveryState::Exhausted);
        assert_eq!(s.status(21).restarts, 2);
        assert_eq!(s.observe(100, true, false), Action::None);
    }

    #[test]
    fn unobserved_overlay_never_launches_automatically_even_after_a_manual_failure() {
        let mut s = Scenario::new(RecoveryPolicy {
            max_restarts: 1,
            ..policy()
        });
        assert_eq!(s.observe(0, true, false), Action::None);
        assert_eq!(s.observe(500, true, false), Action::None);
        assert_eq!(s.status(500).state, RecoveryState::Idle);
        s.command(500, Command::RestartNow);
        assert_eq!(s.observe(500, true, false), Action::Launch);
        assert_eq!(s.observe(520, true, false), Action::None);
        assert_eq!(s.status(520).state, RecoveryState::Idle);
        assert_eq!(s.status(520).restarts, 0);
        assert_eq!(s.supervisor.failures, 0);
        assert_eq!(s.observe(1000, true, false), Action::None);
    }

    #[test]
    fn manual_restart_requires_a_valid_absence_and_wins_at_the_backoff_deadline() {
        let mut s = Scenario::new(RecoveryPolicy {
            only_while_steamvr: false,
            ..policy()
        });
        s.command(0, Command::RestartNow);
        assert_eq!(s.observe(0, false, true), Action::None);
        s.command(1, Command::RestartNow);
        assert!(s.supervisor.observe(None).is_none());
        assert_eq!(s.observe(2, false, false), Action::None);
        assert_eq!(s.observe(12, false, false), Action::Launch);
        s.supervisor.launch_failed(s.at(13));
        s.command(33, Command::RestartNow);
        assert_eq!(s.observe(33, false, false), Action::Launch);
        assert_eq!(s.observe(33, false, false), Action::None);
        assert_eq!(s.status(33).restarts, 1);
        assert_eq!(s.supervisor.failures, 0);
    }

    #[test]
    fn steamvr_gate_uses_a_new_observation_and_clears_waiting_when_removed() {
        let mut s = Scenario::new(policy());
        s.command(0, Command::RestartNow);
        assert_eq!(s.observe(0, false, false), Action::None);
        assert_eq!(s.status(0).state, RecoveryState::WaitingSteamVr);
        let optional = RecoveryPolicy {
            only_while_steamvr: false,
            ..policy()
        };
        s.configure(1, optional);
        assert_eq!(s.status(1).state, RecoveryState::Idle);
        s.observe(2, true, true);
        s.configure(
            3,
            RecoveryPolicy {
                enabled: false,
                ..optional
            },
        );
        s.configure(4, optional);
        assert_eq!(s.observe(5, false, true), Action::None);
        assert_eq!(s.status(5).state, RecoveryState::Watching);
    }

    #[test]
    fn resume_from_watching_preserves_watching() {
        let mut s = Scenario::new(policy());
        s.observe(0, true, true);
        s.command(1, Command::Pause);
        s.command(2, Command::Resume);
        assert_eq!(s.status(2).state, RecoveryState::Watching);
        assert_eq!(s.status(2).next_attempt_in, None);
    }

    #[test]
    fn resume_during_startup_rearms_budget_without_resetting_backoff_history() {
        let mut s = Scenario::new(policy());
        s.observe(0, true, true);
        s.observe(1, true, false);
        assert_eq!(s.observe(11, true, false), Action::Launch);
        s.supervisor.launch_failed(s.at(12));
        assert_eq!(s.observe(32, true, false), Action::Launch);
        s.command(33, Command::Pause);
        s.command(34, Command::Resume);
        assert_eq!(s.status(34).restarts, 0);
        assert_eq!(s.status(34).state, RecoveryState::Starting);
        s.observe(52, true, false);
        assert_eq!(s.status(52).next_attempt_in, Some(Duration::from_secs(40)));
    }

    #[test]
    fn loss_waits_then_starts_once_until_reappearance() {
        let mut s = Scenario::new(policy());
        assert_eq!(s.observe(0, true, true), Action::None);
        assert_eq!(s.status(0).state, RecoveryState::Watching);
        assert_eq!(s.observe(1, true, false), Action::None);
        assert_eq!(s.status(1).next_attempt_in, Some(Duration::from_secs(10)));
        assert_eq!(s.observe(10, true, false), Action::None);
        assert_eq!(s.observe(11, true, false), Action::Launch);
        assert_eq!(s.status(11).state, RecoveryState::Starting);
        assert_eq!(s.command(15, Command::RestartNow), Action::None);
        assert_eq!(s.observe(20, true, false), Action::None);
        assert_eq!(s.observe(29, true, true), Action::None);
        assert_eq!(s.status(29).state, RecoveryState::Watching);
        assert_eq!(s.status(29).restarts, 1);
    }

    #[test]
    fn exponential_backoff_caps_at_five_minutes_and_exhausts_the_budget() {
        let mut s = Scenario::new(RecoveryPolicy {
            restart_delay: Duration::from_secs(120),
            max_restarts: 4,
            ..policy()
        });
        s.observe(0, true, true);
        s.observe(1, true, false);
        let mut launch_at = 121;
        for (attempt, delay) in [240, 300, 300].into_iter().enumerate() {
            assert_eq!(s.observe(launch_at, true, false), Action::Launch);
            assert_eq!(s.status(launch_at).restarts, attempt as u32 + 1);
            let expired_at = launch_at + 20;
            assert_eq!(s.observe(expired_at - 1, true, false), Action::None);
            assert_eq!(s.status(expired_at - 1).state, RecoveryState::Starting);
            assert_eq!(s.observe(expired_at, true, false), Action::None);
            assert_eq!(
                s.status(expired_at).next_attempt_in,
                Some(Duration::from_secs(delay))
            );
            launch_at = expired_at + delay;
            assert_eq!(s.observe(launch_at - 1, true, false), Action::None);
        }
        assert_eq!(s.observe(launch_at, true, false), Action::Launch);
        assert_eq!(s.observe(launch_at + 20, true, false), Action::None);
        assert_eq!(s.status(launch_at + 20).state, RecoveryState::Exhausted);
        assert_eq!(s.status(launch_at + 20).restarts, 4);
        assert_eq!(s.observe(launch_at + 1000, true, false), Action::None);
        s.command(launch_at + 1000, Command::RestartNow);
        assert_eq!(s.observe(launch_at + 1000, true, false), Action::Launch);
        assert_eq!(s.status(launch_at + 1000).restarts, 1);
    }

    #[test]
    fn resume_rearms_exhausted_recovery_and_pause_blocks_automatic_and_manual_launches() {
        let mut s = Scenario::new(RecoveryPolicy {
            max_restarts: 1,
            ..policy()
        });
        s.observe(0, true, true);
        s.observe(1, true, false);
        assert_eq!(s.observe(11, true, false), Action::Launch);
        s.observe(31, true, false);
        assert_eq!(s.status(31).state, RecoveryState::Exhausted);
        assert_eq!(s.command(32, Command::Resume), Action::None);
        assert_eq!(s.status(32).restarts, 0);
        assert_eq!(s.status(32).next_attempt_in, Some(Duration::from_secs(10)));
        s.command(33, Command::Pause);
        assert_eq!(s.status(33).state, RecoveryState::Paused);
        assert_eq!(s.observe(50, true, false), Action::None);
        assert_eq!(s.command(50, Command::RestartNow), Action::None);
        s.command(51, Command::Resume);
        assert_eq!(s.observe(61, true, false), Action::Launch);
        s.command(62, Command::Pause);
        s.command(63, Command::Resume);
        assert_eq!(s.command(64, Command::RestartNow), Action::None);
        assert_eq!(s.status(64).state, RecoveryState::Starting);
    }

    #[test]
    fn steamvr_exit_clears_the_budget_and_requires_rediscovery() {
        let mut s = Scenario::new(policy());
        assert_eq!(s.observe(0, false, true), Action::None);
        assert_eq!(s.status(0).state, RecoveryState::WaitingSteamVr);
        s.observe(1, true, true);
        s.observe(2, true, false);
        assert_eq!(s.observe(12, true, false), Action::Launch);
        s.observe(32, true, false);
        assert_eq!(s.status(32).next_attempt_in, Some(Duration::from_secs(20)));
        assert_eq!(s.observe(33, false, true), Action::None);
        assert_eq!(
            s.status(33),
            RecoveryStatus {
                state: RecoveryState::WaitingSteamVr,
                restarts: 0,
                next_attempt_in: None,
            }
        );
        s.command(34, Command::RestartNow);
        assert_eq!(s.observe(34, false, false), Action::None);
        assert_eq!(s.observe(100, true, false), Action::None);
        assert_eq!(s.status(100).state, RecoveryState::Idle);
        s.observe(101, true, true);
        s.observe(102, true, false);
        assert_eq!(s.status(102).next_attempt_in, Some(Duration::from_secs(10)));
    }

    #[test]
    fn steamvr_optional_can_recover_outside_vr_but_resets_on_an_observed_exit() {
        let mut s = Scenario::new(RecoveryPolicy {
            only_while_steamvr: false,
            ..policy()
        });
        s.observe(0, false, true);
        s.observe(1, false, false);
        assert_eq!(s.observe(11, false, false), Action::Launch);
        s.observe(12, true, true);
        assert_eq!(s.observe(13, false, false), Action::None);
        assert_eq!(s.status(13).state, RecoveryState::WaitingSteamVr);
        assert_eq!(s.status(13).restarts, 0);
        assert_eq!(s.observe(14, false, false), Action::None);
        s.observe(15, false, true);
        s.observe(16, false, false);
        assert_eq!(s.observe(26, false, false), Action::Launch);
    }

    #[test]
    fn coalesced_disable_and_enable_clears_previous_attempts_and_observations() {
        let mut s = Scenario::new(policy());
        s.observe(0, true, true);
        s.observe(1, true, false);
        assert_eq!(s.observe(11, true, false), Action::Launch);
        s.observe(31, true, false);
        assert_eq!(s.status(31).restarts, 1);
        assert_eq!(s.status(31).state, RecoveryState::Backoff);

        let (tx, mut rx) = watch::channel(policy());
        let next = RecoveryPolicy {
            generation: 1,
            ..policy()
        };
        tx.send_replace(RecoveryPolicy {
            enabled: false,
            ..next
        });
        tx.send_replace(next);
        s.configure(32, *rx.borrow_and_update());

        assert_eq!(s.status(32).restarts, 0);
        assert_eq!(s.observe(100, true, false), Action::None);
        assert_eq!(s.status(100).state, RecoveryState::Idle);
        s.observe(101, true, true);
        s.observe(102, true, false);
        assert_eq!(s.observe(112, true, false), Action::Launch);
    }

    #[test]
    fn policy_changes_apply_to_current_backoff_and_disabled_state() {
        let mut s = Scenario::new(policy());
        s.observe(0, true, true);
        s.observe(1, true, false);
        s.configure(
            4,
            RecoveryPolicy {
                restart_delay: Duration::from_secs(5),
                ..policy()
            },
        );
        assert_eq!(s.status(4).next_attempt_in, Some(Duration::from_secs(2)));
        assert_eq!(s.observe(6, true, false), Action::Launch);
        s.observe(26, true, false);
        s.configure(
            27,
            RecoveryPolicy {
                max_restarts: 1,
                ..policy()
            },
        );
        assert_eq!(s.status(27).state, RecoveryState::Exhausted);
        s.configure(28, policy());
        assert_eq!(s.status(28).next_attempt_in, Some(Duration::from_secs(18)));
        s.configure(
            29,
            RecoveryPolicy {
                enabled: false,
                ..policy()
            },
        );
        assert_eq!(s.status(29).state, RecoveryState::Disabled);
        assert_eq!(s.observe(30, true, true), Action::None);
        assert_eq!(s.command(31, Command::RestartNow), Action::None);
        s.configure(32, policy());
        assert_eq!(s.observe(100, true, false), Action::None);
        assert_eq!(s.status(100).state, RecoveryState::Idle);
        s.observe(101, false, true);
        assert_eq!(s.status(101).state, RecoveryState::WaitingSteamVr);
        s.configure(
            102,
            RecoveryPolicy {
                only_while_steamvr: false,
                ..policy()
            },
        );
        s.observe(103, false, true);
        assert_eq!(s.status(103).state, RecoveryState::Watching);
    }

    #[test]
    fn only_sixty_seconds_of_uninterrupted_running_resets_attempts_and_backoff() {
        let mut s = Scenario::new(policy());
        s.observe(0, true, true);
        s.observe(1, true, false);
        s.observe(11, true, false);
        s.observe(31, true, false);
        assert_eq!(s.observe(51, true, false), Action::Launch);
        s.observe(52, true, true);
        s.observe(111, true, true);
        assert_eq!(s.status(111).restarts, 2);
        s.observe(112, true, false);
        assert_eq!(s.status(112).next_attempt_in, Some(Duration::from_secs(20)));
        s.observe(113, true, true);
        assert!(s.supervisor.observe(None).is_none());
        s.observe(200, true, true);
        assert_eq!(s.status(200).restarts, 2);
        s.observe(259, true, true);
        assert_eq!(s.status(259).restarts, 2);
        s.observe(260, true, true);
        assert_eq!(s.status(260).restarts, 0);
        s.observe(261, true, false);
        assert_eq!(s.status(261).next_attempt_in, Some(Duration::from_secs(10)));
    }

    struct MockProbe {
        present: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
    }

    impl ProcessProbe for MockProbe {
        fn snapshot(&self) -> Option<VrProcessSnapshot> {
            self.calls.fetch_add(1, SeqCst);
            Some(VrProcessSnapshot {
                steamvr: true,
                xsoverlay: self.present.load(SeqCst),
            })
        }
    }

    struct FailingLauncher(Arc<AtomicUsize>);

    impl XsOverlayLauncher for FailingLauncher {
        fn launch(&self) -> io::Result<()> {
            self.0.fetch_add(1, SeqCst);
            Err(io::Error::other("mock launch failure"))
        }
    }

    #[test]
    fn obsolete_or_cancelled_launches_never_enter_the_launcher() {
        let current = RecoveryPolicy {
            only_while_steamvr: false,
            ..policy()
        };
        let (config, generation) = watch::channel(current);
        let (pause, pause_generation) = watch::channel(false);
        let count = Arc::new(AtomicUsize::new(0));
        let launcher = FailingLauncher(count.clone());
        let launch =
            |generation: &_, pause: &_| launch_if_current(generation, pause, &launcher, || true);
        let mut s = Scenario::new(current);
        s.observe(0, false, true);
        s.observe(1, false, false);
        let pending = s.supervisor.observe(Some(Observation {
            steamvr: false,
            xsoverlay: false,
            now: s.at(11),
        }));
        assert!(matches!(pending, Some(LaunchRequest::Automatic)));

        // Model a worker admitted to the pool only after the policy changed.
        config.send_replace(policy());
        assert!(launch(&generation, &pause_generation).is_none());
        s.configure(11, policy());
        assert_eq!(s.status(11).restarts, 0);
        assert_eq!(s.status(11).state, RecoveryState::WaitingSteamVr);
        config.send_replace(current);
        assert!(launch(&generation, &pause_generation).is_none());

        let current_generation = config.subscribe();
        // Submit, then Pause and Resume before releasing the queued worker.
        pause.send_replace(true);
        assert!(launch(&current_generation, &pause_generation).is_none());
        pause.send_replace(false);
        assert!(launch(&current_generation, &pause_generation).is_none());
        let pause_generation = pause.subscribe();
        let claimed = Arc::new(AtomicBool::new(false));
        let (_reply, result) = oneshot::channel();
        let pending = PendingLaunch {
            request: LaunchRequest::Automatic,
            generation: current.generation,
            deadline: time::Instant::now() + LAUNCH_TIMEOUT,
            pause_generation: pause_generation.clone(),
            claimed: claimed.clone(),
            result,
        };
        drop(pending);
        assert!(
            launch_if_current(&current_generation, &pause_generation, &launcher, || {
                !claimed.swap(true, SeqCst)
            })
            .is_none()
        );
        drop(config);
        assert!(launch(&current_generation, &pause_generation).is_none());
        assert_eq!(count.load(SeqCst), 0);
    }

    struct SlowLauncher {
        entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        calls: Arc<AtomicUsize>,
    }

    impl XsOverlayLauncher for SlowLauncher {
        fn launch(&self) -> io::Result<()> {
            self.calls.fetch_add(1, SeqCst);
            if let Some(entered) = self.entered.lock().unwrap().take() {
                let _ = entered.send(());
                let _ = self
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(15));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn closing_policy_stops_without_waiting_for_running_launch() {
        stop_during_launch(false).await;
    }

    #[tokio::test]
    async fn aborting_during_a_slow_launch_prevents_any_followup_launch() {
        stop_during_launch(true).await;
    }

    async fn stop_during_launch(abort: bool) {
        let (entered, entering) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let policy = policy();
        let (config_tx, config) = watch::channel(policy);
        let (pause, pause_rx) = watch::channel(false);
        let (restart_tx, restart_rx) = mpsc::channel(1);
        let (status_tx, mut status) =
            watch::channel(Supervisor::new(policy).status(Instant::now()));
        let mut task = tokio::spawn(run(
            config,
            pause_rx,
            restart_rx,
            status_tx,
            MockProbe {
                present: Arc::new(AtomicBool::new(false)),
                calls: probe_calls.clone(),
            },
            SlowLauncher {
                entered: std::sync::Mutex::new(Some(entered)),
                release: std::sync::Mutex::new(released),
                calls: calls.clone(),
            },
        ));
        restart_tx
            .send(RestartRequest::capture(pause.subscribe(), None).unwrap())
            .await
            .unwrap();
        time::timeout(Duration::from_secs(2), entering)
            .await
            .unwrap()
            .unwrap();
        wait_for_status(&mut status, |s| s.state == RecoveryState::Starting).await;
        pause.send(true).unwrap();
        wait_for_status(&mut status, |s| s.state == RecoveryState::Paused).await;
        let observed = probe_calls.load(SeqCst);
        restart_tx
            .send(RestartRequest::capture(pause.subscribe(), None).unwrap())
            .await
            .unwrap();
        if abort {
            task.abort();
            assert!((&mut task).await.unwrap_err().is_cancelled());
        } else {
            drop(config_tx);
            time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
        }
        release.send(()).unwrap();
        assert!(restart_tx.is_closed());
        assert_eq!(calls.load(SeqCst), 1);
        assert_eq!(probe_calls.load(SeqCst), observed);
    }

    #[tokio::test]
    async fn launch_deadline_consumes_an_attempt_while_native_worker_is_blocked() {
        let (entered, entering) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let policy = RecoveryPolicy {
            max_restarts: 1,
            ..policy()
        };
        let (config_tx, config) = watch::channel(policy);
        let (pause, pause_rx) = watch::channel(false);
        let (restart_tx, restart_rx) = mpsc::channel(1);
        let (status_tx, mut status) =
            watch::channel(Supervisor::new(policy).status(Instant::now()));
        let present = Arc::new(AtomicBool::new(true));
        let task = tokio::spawn(run(
            config,
            pause_rx,
            restart_rx,
            status_tx,
            MockProbe {
                present: present.clone(),
                calls: Arc::new(AtomicUsize::new(0)),
            },
            SlowLauncher {
                entered: Mutex::new(Some(entered)),
                release: Mutex::new(released),
                calls: Arc::new(AtomicUsize::new(0)),
            },
        ));
        wait_for_status(&mut status, |s| s.state == RecoveryState::Watching).await;
        present.store(false, SeqCst);
        restart_tx
            .send(RestartRequest::capture(pause.subscribe(), None).unwrap())
            .await
            .unwrap();
        time::timeout(Duration::from_secs(2), entering)
            .await
            .unwrap()
            .unwrap();
        time::pause();
        time::advance(LAUNCH_TIMEOUT).await;
        let exhausted = wait_for_status(&mut status, |s| s.state == RecoveryState::Exhausted).await;
        assert_eq!(exhausted.restarts, 1);
        drop(config_tx);
        task.await.unwrap();
        release.send(()).unwrap();
    }

    async fn wait_for_status(
        status: &mut watch::Receiver<RecoveryStatus>,
        predicate: impl Fn(&RecoveryStatus) -> bool,
    ) -> RecoveryStatus {
        *time::timeout(Duration::from_secs(120), status.wait_for(predicate))
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn driver_handles_launch_error_and_stops_probing_after_abort() {
        let policy = policy();
        let (_config_tx, config) = watch::channel(policy);
        let (pause, pause_rx) = watch::channel(false);
        let (restart_tx, restart_rx) = mpsc::channel(1);
        let (status_tx, mut status) =
            watch::channel(Supervisor::new(policy).status(Instant::now()));
        let present = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let launches = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(run(
            config,
            pause_rx,
            restart_rx,
            status_tx,
            MockProbe {
                present: present.clone(),
                calls: calls.clone(),
            },
            FailingLauncher(launches.clone()),
        ));
        wait_for_status(&mut status, |s| s.state == RecoveryState::Watching).await;
        present.store(false, SeqCst);
        restart_tx
            .send(RestartRequest::capture(pause.subscribe(), None).unwrap())
            .await
            .unwrap();
        let failure = wait_for_status(&mut status, |s| {
            s.state == RecoveryState::Backoff && s.restarts == 1
        })
        .await;
        let delay = failure.next_attempt_in.unwrap();
        assert!(!delay.is_zero() && delay <= Duration::from_secs(20));
        assert_eq!(launches.load(SeqCst), 1);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let stopped_at = calls.load(SeqCst);
        time::pause();
        time::advance(Duration::from_secs(300)).await;
        assert_eq!(calls.load(SeqCst), stopped_at);
        assert_eq!(launches.load(SeqCst), 1);
        assert!(status.has_changed().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn driver_reacts_to_config_and_commands_without_polling_while_inactive() {
        let disabled = RecoveryPolicy {
            enabled: false,
            ..policy()
        };
        let (config_tx, config) = watch::channel(disabled);
        let (pause, pause_rx) = watch::channel(true);
        let (restart_tx, restart_rx) = mpsc::channel(1);
        let (status_tx, mut status) =
            watch::channel(Supervisor::new(disabled).status(Instant::now()));
        let calls = Arc::new(AtomicUsize::new(0));
        let launches = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(run(
            config,
            pause_rx,
            restart_rx,
            status_tx,
            MockProbe {
                present: Arc::new(AtomicBool::new(true)),
                calls: calls.clone(),
            },
            FailingLauncher(launches.clone()),
        ));
        time::advance(Duration::from_secs(30)).await;
        assert_eq!(calls.load(SeqCst), 0);
        config_tx.send(policy()).unwrap();
        wait_for_status(&mut status, |s| s.state == RecoveryState::Watching).await;
        pause.send(true).unwrap();
        wait_for_status(&mut status, |s| s.state == RecoveryState::Paused).await;
        let paused_at = calls.load(SeqCst);
        restart_tx
            .send(RestartRequest::capture(pause.subscribe(), None).unwrap())
            .await
            .unwrap();
        time::advance(Duration::from_secs(30)).await;
        assert_eq!(calls.load(SeqCst), paused_at);
        assert_eq!(launches.load(SeqCst), 0);
        // Deliver only the final policy version, as in consecutive OFF/ON saves.
        let disabled = RecoveryPolicy {
            generation: 1,
            ..disabled
        };
        config_tx.send_replace(disabled);
        pause.send_replace(false);
        config_tx.send_replace(RecoveryPolicy {
            generation: 1,
            ..policy()
        });
        wait_for_status(&mut status, |s| s.state == RecoveryState::Watching).await;
        config_tx.send(disabled).unwrap();
        wait_for_status(&mut status, |s| s.state == RecoveryState::Disabled).await;
        let disabled_at = calls.load(SeqCst);
        time::advance(Duration::from_secs(30)).await;
        assert_eq!(calls.load(SeqCst), disabled_at);
        drop(config_tx);
        time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }
}

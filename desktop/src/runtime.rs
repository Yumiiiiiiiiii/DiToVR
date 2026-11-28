//! Experimental host adapter. Production Core stays unchanged.
//! All three renderers use these same services, settings, validation and audio.
pub use ditovr_core::config::ThemePreference as Theme;
#[cfg(not(feature = "microsoft-store"))]
use ditovr_core::vr::startup;
use ditovr_core::{
    audio,
    config::{self, Config, OverlayAnchor, OverlayMode, ThemePreference},
    diagnostics::{Diagnostics, Source},
    discord::{
        notifier::DiscordRPCNotifier,
        presence,
        receive::{BotStatus, ReceiveControl, ReceiveMode},
    },
    system,
    vr::{
        self, XsOverlaySender,
        overlay_placement::overlay_placement,
        routing::{OverlayReason, OverlayRoute, OverlayService, OverlayStatus},
        settings_page::{
            EditSource, PREVIEW_NOTIFICATION_BODY, PREVIEW_NOTIFICATION_TITLE, SettingsCommand,
            SettingsHost, SettingsPage, SettingsPatch, SettingsSnapshot, SettingsValues,
            dispatch_page_command, resolve_save_conflicts,
        },
        supervisor::{self, Command, RecoveryPolicy, RecoveryState, RecoveryStatus},
    },
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, mpsc, watch};

/// メッセージリンクからチャンネルIDだけを取り出す。URLへの通信は行わない。
/// 現行React版と同じホスト・パス・u64範囲を受け付ける。
pub fn channel_id_from_input(text: &str) -> Option<String> {
    let text = text.trim();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let id = if digits(text) {
        text.to_owned()
    } else {
        let url = reqwest::Url::parse(text).ok()?;
        if url.scheme() != "https"
            || !matches!(
                url.host_str()?,
                "discord.com" | "canary.discord.com" | "ptb.discord.com"
            )
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let path = url.path().strip_suffix('/').unwrap_or(url.path());
        let parts: Vec<_> = path.split('/').collect();
        match parts.as_slice() {
            ["", "channels", group, id] if *group == "@me" || digits(group) => (*id).to_owned(),
            ["", "channels", group, id, message]
                if (*group == "@me" || digits(group)) && digits(message) =>
            {
                (*id).to_owned()
            }
            _ => return None,
        }
    };
    if !digits(&id) || id.starts_with('0') || id.len() > 20 || id.parse::<u64>().is_err() {
        return None;
    }
    Some(id)
}

#[derive(Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub discord: u8,
    pub overlay: bool,
    pub overlay_mode: OverlayMode,
    pub overlay_anchor: OverlayAnchor,
    pub overlay_x: f64,
    pub overlay_y: f64,
    pub overlay_z: f64,
    pub overlay_width_m: f64,
    pub overlay_scale: f64,
    pub overlay_rotation_deg: f64,
    pub overlay_opacity: f64,
    pub overlay_distance_m: f64,
    pub overlay_status: OverlayStatus,
    pub running: bool,
    pub sound_only: bool,
    pub sound: String,
    pub volume: f64,
    pub theme: ThemePreference,
    pub receive: ReceiveMode,
    pub client_id: String,
    pub redirect_uri: String,
    pub secret_set: bool,
    pub allowlist: String,
    pub bot_set: bool,
    pub bot_guild: String,
    pub bot_user: String,
    pub bot_status: BotStatus,
    pub auto_exit: bool,
    pub recovery_policy: RecoveryPolicy,
    pub recovery_status: RecoveryStatus,
    pub timeout: f64,
    pub max_title: usize,
    pub max_content: usize,
    pub message: String,
    pub error: bool,
    pub conflict_warning: Option<String>,
    pub settings_revision: u64,
    pub preview: bool,
    pub received: u64,
    pub sent: u64,
    pub tests: u64,
    pub onboarding: bool,
}

// Secret fields are input only. Never derive Debug, Serialize or return Config.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Patch {
    pub sound_only: Option<bool>,
    pub sound: Option<String>,
    pub volume: Option<f64>,
    pub theme: Option<ThemePreference>,
    pub receive: Option<ReceiveMode>,
    pub client_id: Option<String>,
    pub secret: Option<String>,
    pub redirect_uri: Option<String>,
    pub allowlist: Option<String>,
    pub bot_token: Option<String>,
    pub bot_guild: Option<String>,
    pub bot_user: Option<String>,
    pub auto_exit: Option<bool>,
    pub overlay_mode: Option<OverlayMode>,
    pub overlay_anchor: Option<OverlayAnchor>,
    pub overlay_x: Option<f64>,
    pub overlay_y: Option<f64>,
    pub overlay_z: Option<f64>,
    pub overlay_width_m: Option<f64>,
    pub overlay_scale: Option<f64>,
    pub overlay_rotation_deg: Option<f64>,
    pub overlay_opacity: Option<f64>,
    pub overlay_distance_m: Option<f64>,
    pub xsoverlay_recovery: Option<bool>,
    pub xsoverlay_recovery_only_while_steamvr: Option<bool>,
    pub xsoverlay_recovery_delay_secs: Option<u32>,
    pub xsoverlay_recovery_max_restarts: Option<u32>,
    pub timeout: Option<f64>,
    pub max_title: Option<usize>,
    pub max_content: Option<usize>,
    #[serde(skip)]
    pub edit_source: Option<EditSource>,
    #[serde(skip)]
    pub base_values: Option<SettingsValues>,
    #[serde(skip)]
    pub(crate) vr_request: Option<(Arc<AtomicBool>, u64)>,
}

struct Services {
    vr_alive: Arc<AtomicBool>,
    draft_sync: Arc<std::sync::Mutex<SharedDraftState>>,
    #[cfg(test)]
    fake_overlay_instance: Arc<()>,
    #[cfg(test)]
    fake_queue: Option<mpsc::Receiver<vr::QueuedNotification>>,
    #[cfg(test)]
    fake_notifier_config: Config,
    sender: XsOverlaySender,
    overlay: Option<OverlayService>,
    overlay_mode: OverlayMode,
    recovery: Option<RecoveryService>,
    vr_views: Option<mpsc::UnboundedSender<SettingsSnapshot>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    overlay_tasks: Vec<tokio::task::JoinHandle<()>>,
    _instance: Instance,
}

// Desktop unit tests link Core as a normal dependency, so Core's cfg(test)
// guards do not apply. Recovery must use an explicitly offline probe/launcher.
#[cfg(test)]
struct OfflineProbe;
#[cfg(test)]
impl supervisor::ProcessProbe for OfflineProbe {
    fn snapshot(&self) -> Option<system::VrProcessSnapshot> {
        Some(system::VrProcessSnapshot::default())
    }
}
#[cfg(test)]
struct OfflineLauncher;
#[cfg(test)]
impl supervisor::XsOverlayLauncher for OfflineLauncher {
    fn launch(&self) -> std::io::Result<()> {
        Err(std::io::Error::other(
            "Steam launch is disabled in unit tests",
        ))
    }
}

impl Services {
    async fn stop_receivers(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
    }

    async fn stop(mut self) -> bool {
        self.vr_alive.store(false, Ordering::SeqCst);
        {
            let mut sync = self.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
            sync.vr_generation += 1;
            sync.vr_unsaved = None;
            sync.vr_inflight = None;
            if let Some(gate) = &sync.update_gate {
                gate.set_vr_editing(false);
            }
        }
        let recovery = self.recovery.take().map(|recovery| {
            let RecoveryService { policy, task, .. } = recovery;
            // Closing the policy channel also invalidates queued launches.
            drop(policy);
            task
        });
        self.stop_receivers().await;
        for task in &self.overlay_tasks {
            task.abort();
        }
        for task in self.overlay_tasks {
            let _ = task.await;
        }
        let overlay_stopped = match self.overlay {
            Some(overlay) => overlay.stop().await,
            None => true,
        };
        if let Some(task) = recovery {
            let _ = task.await;
        }
        overlay_stopped
    }

    /// Waits for recovery to end, so no queued XSOverlay launch outlives its route.
    async fn stop_recovery(&mut self) {
        if let Some(RecoveryService { policy, task, .. }) = self.recovery.take() {
            drop(policy);
            task.abort();
            let _ = task.await;
        }
    }

    fn detach_recovery_into_tasks(&mut self) {
        if let Some(RecoveryService { policy, task, .. }) = self.recovery.take() {
            // Closing the policy channel invalidates queued launches before awaiting stop.
            drop(policy);
            self.tasks.push(task);
        }
    }

    fn configure_recovery(&mut self, policy: RecoveryPolicy, paused: bool, mode: OverlayMode) {
        if matches!(mode, OverlayMode::Native | OverlayMode::Disabled) {
            if let Some(RecoveryService { policy, task, .. }) = self.recovery.take() {
                drop(policy);
                task.abort();
            }
            return;
        }
        if let Some(recovery) = &self.recovery {
            recovery.policy.send_modify(|previous| {
                let generation = previous
                    .generation
                    .wrapping_add(u64::from(previous.enabled && !policy.enabled));
                *previous = RecoveryPolicy {
                    generation,
                    ..policy
                };
            });
            if !policy.enabled {
                // Reset Pause even if the policy watch coalesces OFF and ON.
                recovery.pause.send_replace(false);
            }
        } else if policy.enabled {
            let (policy, config_rx) = watch::channel(policy);
            let (pause, pause_rx) = watch::channel(paused);
            let (restart, restart_rx) = mpsc::channel(8);
            let mut initial_status = inactive_recovery_status(true);
            if paused {
                initial_status.state = RecoveryState::Paused;
            }
            let (status_tx, status) = watch::channel(initial_status);
            #[cfg(not(test))]
            let task = tokio::spawn(supervisor::run_routed(
                config_rx,
                pause_rx,
                restart_rx,
                status_tx,
                supervisor::SystemProbe,
                supervisor::SteamLauncher,
                self.overlay.as_ref().map(|overlay| overlay.routing.clone()),
            ));
            #[cfg(test)]
            let task = tokio::spawn(supervisor::run_routed(
                config_rx,
                pause_rx,
                restart_rx,
                status_tx,
                OfflineProbe,
                OfflineLauncher,
                self.overlay.as_ref().map(|overlay| overlay.routing.clone()),
            ));
            self.recovery = Some(RecoveryService {
                policy,
                pause,
                restart,
                status,
                task,
            });
        }
    }

    fn overlay_status(&self) -> Option<OverlayStatus> {
        self.overlay
            .as_ref()
            .map(|overlay| overlay.routing.status())
    }
}

struct RecoveryService {
    policy: watch::Sender<RecoveryPolicy>,
    pause: watch::Sender<bool>,
    restart: mpsc::Sender<supervisor::RestartRequest>,
    status: watch::Receiver<RecoveryStatus>,
    task: tokio::task::JoinHandle<()>,
}
#[derive(Default)]
struct SharedDraftState {
    desktop_generation: u64,
    vr_generation: u64,
    vr_inflight: Option<u64>,
    desktop_unsaved: Option<SettingsPatch>,
    vr_unsaved: Option<SettingsPatch>,
    update_gate: Option<Arc<crate::update::UpdateGate>>,
}

#[cfg(test)]
type SaveBarrier = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

struct Inner {
    cfg: Config,
    revision: u64,
    services: Option<Services>,
    recovery_paused: bool,
    shutting_down: bool,
    message: String,
    error: bool,
    conflict_warning: Option<String>,
    blocked: bool,
    /// 起動時の旧設定の移行に失敗している。設定ファイルを作ると以後の移行が無効になるため、作らない。
    migration_failed: bool,
}
/// 操作の結果文言。操作は完了したが、続けて知らせるべき失敗がある場合（保存後の再接続失敗）は `warning`。
struct Reply {
    message: String,
    warning: bool,
    conflict_warning: Option<String>,
}
impl From<&str> for Reply {
    fn from(message: &str) -> Self {
        Self {
            message: message.into(),
            warning: false,
            conflict_warning: None,
        }
    }
}
impl From<String> for Reply {
    fn from(message: String) -> Self {
        Self {
            message,
            warning: false,
            conflict_warning: None,
        }
    }
}
/// 保存がディスクに成功したあとの再接続の結果と競合警告を、画面へ返す文言にする。
/// 保存は完了しているので Err にはせず（画面は保存済みとして再同期される）、失敗だけを警告にする。
fn saved_reply_with_conflict(
    saved: &str,
    conflict_warning: Option<String>,
    reconnect: Result<(), String>,
) -> Reply {
    match (conflict_warning, reconnect) {
        (None, Ok(())) => saved.into(),
        (None, Err(reason)) => Reply {
            message: format!("設定は保存しましたが、受信を再開できませんでした。{reason}"),
            warning: true,
            conflict_warning: None,
        },
        (Some(conflict), Ok(())) => Reply {
            message: format!("{saved} 警告: {conflict}"),
            warning: true,
            conflict_warning: Some(conflict),
        },
        (Some(conflict), Err(reason)) => Reply {
            message: format!(
                "設定は保存しましたが、受信を再開できませんでした。{reason} 警告: {conflict}"
            ),
            warning: true,
            conflict_warning: Some(conflict),
        },
    }
}
#[cfg(test)]
type SoundProbe = Box<dyn FnOnce() -> Result<(), &'static str> + Send>;
#[derive(Clone)]
pub struct Runtime {
    // Dropping the services signals the native worker before the executor joins it.
    inner: Arc<Mutex<Inner>>,
    dispatch_lock: Arc<Mutex<()>>,
    draft_sync: Arc<std::sync::Mutex<SharedDraftState>>,
    vr_command_wait: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    executor: Arc<tokio::runtime::Runtime>,
    path: Arc<PathBuf>,
    preview: bool,
    /// -debug: XSOverlayへ送らず、Discord受信の診断だけを行う。
    debug: bool,
    #[cfg(test)]
    offline_receive: bool,
    #[cfg(test)]
    fail_save: Arc<AtomicBool>,
    #[cfg(test)]
    save_barrier: Arc<std::sync::Mutex<Option<SaveBarrier>>>,
    #[cfg(test)]
    sound_probe: Arc<std::sync::Mutex<Option<SoundProbe>>>,
    discord: Arc<AtomicU8>,
    sound_only: Arc<AtomicBool>,
    notification_timeout: Arc<AtomicU64>,
    control: ReceiveControl,
    whitelist: Arc<AtomicU8>,
    diagnostics: Diagnostics,
    pub exit: Arc<AtomicBool>,
}

pub struct UpdatePause {
    pub was_running: bool,
    pub overlay_stopped: bool,
}
pub static OPTIONS: std::sync::OnceLock<Options> = std::sync::OnceLock::new();

/// 起動引数から決まる動作。プレビューは実設定の読み書きと外部接続をしない。
#[derive(Clone, Default)]
pub struct Options {
    pub preview: bool,
    pub setup: bool,
    pub launch_mode: Option<bool>,
    pub debug: bool,
    pub dev: bool,
    pub overlay_trace: bool,
}

fn service_executor() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| "バックグラウンド処理を開始できません。".to_string())
}

#[cfg(feature = "microsoft-store")]
pub fn unregister_steamvr_startup() -> i32 {
    0
}

#[cfg(all(test, feature = "microsoft-store"))]
#[test]
fn store_startup_cleanup_is_a_no_op() {
    assert!(crate::update::store_managed());
    assert_eq!(unregister_steamvr_startup(), 0);
}

#[cfg(not(feature = "microsoft-store"))]
pub fn unregister_steamvr_startup() -> i32 {
    if cfg!(test) {
        return 1;
    }
    if crate::update::store_managed() {
        return 0;
    }
    if !system::has_unelevated_token() {
        return 4;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .spawn(move || {
            let _ = tx.send(startup::unregister_for_uninstall());
        })
        .is_err()
    {
        eprintln!("Cannot start SteamVR startup cleanup");
        return 1;
    }
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(startup::State::NotRegistered) => 0,
        Ok(startup::State::Error(reason)) => {
            eprintln!("SteamVR startup cleanup: {reason}");
            1
        }
        Ok(_) => 2,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => 3,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => 1,
    }
}

impl Runtime {
    pub fn new(options: &Options) -> Result<Self, String> {
        if cfg!(test) && !options.preview {
            return Err("実設定へのアクセスはテストでは無効です。".into());
        }
        let (path, problem) = if options.preview {
            (
                std::env::temp_dir().join("ditovr-preview-no-writes/config.json"),
                None,
            )
        } else {
            let appdata =
                PathBuf::from(std::env::var_os("APPDATA").ok_or("AppDataが見つかりません。")?);
            let directory = appdata.join(crate::paths::CONFIG_DIRECTORY);
            std::fs::create_dir_all(&directory).map_err(|_| "設定の保存先を作成できません。")?;
            let path = directory.join("config.json");
            let sources = crate::paths::config_sources(&appdata);
            let refs: Vec<&std::path::Path> = sources.iter().map(|p| p.as_path()).collect();
            let problem = crate::paths::migrate_config(&path, &refs).err().map(|_| {
                "旧設定を移行できませんでした。以前の保存先と新しい保存先を確認してください。"
                    .to_string()
            });
            (path, problem)
        };
        let mut runtime = Self::at(path, options.preview, problem)?;
        runtime.debug = options.debug;
        if let Some(enabled) = options.launch_mode {
            runtime.apply_launch_mode(enabled);
        }
        Ok(runtime)
    }
    /// --sound-only / --normal。保存に失敗したら現在の設定を変えずに理由を表示する。
    fn apply_launch_mode(&self, enabled: bool) {
        let result = self.executor.block_on(async {
            let mut inner = self.inner.lock().await;
            if inner.blocked {
                return Err("設定ファイルを確認してください。".to_string());
            }
            let mut next = inner.cfg.clone();
            next.notification_sound_only = enabled;
            next.validate().map_err(String::from)?;
            if !self.preview {
                config::save_sound_only_at(&self.path, enabled).map_err(|_| {
                    "通知モードを保存できませんでした。保存先を確認してください。".to_string()
                })?;
            }
            inner.cfg = next;
            self.sound_only.store(enabled, Ordering::SeqCst);
            Ok(())
        });
        if let Err(message) = result {
            self.executor.block_on(async {
                let mut inner = self.inner.lock().await;
                // 起動時の理由（読み込み失敗・移行失敗）は上書きしない。設定が未入力の初回起動では、
                // 初回案内が出ているので設定エラーとしては表示しない。
                if inner.blocked || inner.migration_failed || inner.cfg.needs_onboarding() {
                    return;
                }
                inner.message = message;
                inner.error = true;
            });
        }
    }
    /// 通常起動では画面表示と同時に受信を開始する(設定中の--setupでは停止のまま)。
    pub fn autostart(&self) {
        // 設定を読めない・旧設定の移行に失敗している間は接続しない（起動時の理由の文言を上書きしないため）。
        if self.preview
            || self.executor.block_on(async {
                let inner = self.inner.lock().await;
                inner.blocked || inner.migration_failed
            })
        {
            return;
        }
        let _ = self.execute("connect", Patch::default());
    }
    fn at(path: PathBuf, preview: bool, problem: Option<String>) -> Result<Self, String> {
        let loaded = if preview {
            Ok(Self::preview_config())
        } else {
            config::setup_defaults(&path)
        };
        let (cfg, blocked) = match loaded {
            Ok(c) => (c, false),
            Err(_) => (Config::default(), true),
        };
        if !preview {
            config::set_config_path(path.clone()).map_err(|_| "設定の保存先を設定できません。")?;
        }
        let executor = service_executor()?;
        let migration_failed = problem.is_some();
        let message = if blocked {
            "設定を復号・読み込みできませんでした。元のファイルは上書きしません。".to_string()
        } else if let Some(problem) = problem {
            problem
        } else if preview {
            "プレビュー · 外部接続なし / 設定は保存しません".to_string()
        } else {
            "設定はこのPCに保存されます。".to_string()
        };
        let error = blocked || migration_failed;
        Ok(Self {
            executor: Arc::new(executor),
            path: Arc::new(path),
            preview,
            debug: false,
            #[cfg(test)]
            offline_receive: false,
            #[cfg(test)]
            fail_save: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            save_barrier: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(test)]
            sound_probe: Arc::new(std::sync::Mutex::new(None)),
            discord: Arc::new(AtomicU8::new(if preview { 2 } else { 0 })),
            sound_only: Arc::new(AtomicBool::new(cfg.notification_sound_only)),
            notification_timeout: Arc::new(AtomicU64::new(cfg.notification_timeout.to_bits())),
            control: ReceiveControl::new(&cfg),
            whitelist: Arc::new(AtomicU8::new(0)),
            diagnostics: Diagnostics::default(),
            exit: Arc::new(AtomicBool::new(false)),
            dispatch_lock: Arc::new(Mutex::new(())),
            inner: Arc::new(Mutex::new(Inner {
                cfg,
                revision: 0,
                services: None,
                recovery_paused: false,
                shutting_down: false,
                message,
                error,
                conflict_warning: None,
                blocked,
                migration_failed,
            })),
            draft_sync: Arc::new(std::sync::Mutex::new(SharedDraftState::default())),
            vr_command_wait: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    /// 既存の UpdateGate を接続し、VR 側の未保存編集状態を自動更新ゲートへ反映する。
    pub fn attach_update_gate(&self, gate: Arc<crate::update::UpdateGate>) {
        let mut sync = self.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
        let vr_editing = sync.vr_unsaved.is_some() || sync.vr_inflight.is_some();
        gate.set_vr_editing(vr_editing);
        sync.update_gate = Some(gate);
    }

    /// デスクトップ側の未保存編集差分を共有する（UI スレッドから非ブロッキングで呼べる）。
    pub fn publish_desktop_draft(&self, unsaved: Option<SettingsPatch>) {
        let mut sync = self.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
        sync.desktop_generation += 1;
        sync.desktop_unsaved = unsaved.filter(|patch| !patch.is_empty());
    }

    fn vr_input_sender(
        &self,
        sender: mpsc::UnboundedSender<SettingsCommand>,
        alive: Arc<AtomicBool>,
    ) -> vr::settings_page::SettingsInputSender {
        let drafts = self.draft_sync.clone();
        vr::settings_page::SettingsInputSender::new(move |page, command| {
            let mut sync = drafts.lock().unwrap_or_else(|e| e.into_inner());
            if !alive.load(Ordering::SeqCst) || sender.is_closed() {
                return Err("VR設定サービスは停止しています。".into());
            }
            if sync
                .update_gate
                .as_ref()
                .is_some_and(|gate| !gate.try_begin_vr_input())
            {
                return Err("更新を適用中です。".into());
            }
            sync.vr_generation += 1;
            let id = sync.vr_generation;
            sync.vr_inflight = Some(id);
            let command = match command {
                SettingsCommand::SaveSettings(patch) => {
                    let patch = page.pending_save_patch(&patch);
                    sync.vr_unsaved = Some(patch.clone());
                    SettingsCommand::SaveSettings(patch)
                }
                command => command,
            };
            let request = vr::settings_page::SettingsRequest {
                id,
                base: page.saved_values().clone(),
                pending_save: page.pending_save_patch(&SettingsPatch::default()),
                command,
            };
            if sender
                .send(SettingsCommand::Request(Box::new(request)))
                .is_err()
            {
                sync.vr_inflight = None;
                if let Some(gate) = &sync.update_gate {
                    gate.set_vr_editing(sync.vr_unsaved.is_some());
                }
                return Err("操作を送信できませんでした。".into());
            }
            Ok(Some(id))
        })
    }

    fn other_unsaved_draft(&self, source: EditSource) -> Option<SettingsPatch> {
        let sync = self.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
        match source {
            EditSource::Desktop => sync.vr_unsaved.clone(),
            EditSource::Vr => sync.desktop_unsaved.clone(),
        }
    }

    fn clear_unsaved_draft(&self, source: EditSource, generation: u64) {
        let mut sync = self.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
        match source {
            EditSource::Desktop if sync.desktop_generation == generation => {
                sync.desktop_unsaved = None;
            }
            EditSource::Vr if sync.vr_generation == generation => {
                sync.vr_unsaved = None;
                if let Some(gate) = &sync.update_gate {
                    gate.set_vr_editing(sync.vr_inflight.is_some());
                }
            }
            _ => {}
        }
    }

    // Serialize the last generation check and synchronous side effect with
    // input publication. Never hold this lock across an await.
    fn with_current_vr_request<T>(
        &self,
        request: &Option<(Arc<AtomicBool>, u64)>,
        operation: impl FnOnce() -> T,
    ) -> Result<T, String> {
        let sync = self.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((alive, id)) = request
            && (!alive.load(Ordering::SeqCst) || sync.vr_generation != *id)
        {
            return Err("古いVR操作を破棄しました。".into());
        }
        Ok(operation())
    }
    #[cfg(test)]
    pub fn preview_for_test() -> Self {
        Self::at(
            std::env::temp_dir().join("ditovr-repro/config.json"),
            true,
            None,
        )
        .unwrap()
    }
    fn preview_config() -> Config {
        Config {
            client_id: "123456789012345678".into(),
            client_secret: "preview-only".into(),
            theme: ThemePreference::Dark,
            notification_sound: "default".into(),
            notification_volume: 0.6,
            auto_exit_with_vr: false,
            ..Config::default()
        }
    }
    pub fn view(&self) -> View {
        self.executor
            .block_on(async { self.view_of(&*self.inner.lock().await) })
    }
    pub fn config_path(&self) -> PathBuf {
        (*self.path).clone()
    }

    pub fn is_debug(&self) -> bool {
        self.debug
    }

    /// 状態ロックを保持したまま画面用の値を作る。操作の結果文言と同じ瞬間の状態を返すために使う。
    fn view_of(&self, inner: &Inner) -> View {
        {
            let c = &inner.cfg;
            let d = self.diagnostics.snapshot();
            let overlay_status = inner
                .services
                .as_ref()
                .and_then(Services::overlay_status)
                .unwrap_or_else(|| {
                    OverlayStatus::inactive(if c.overlay_mode == OverlayMode::Disabled {
                        OverlayReason::Disabled
                    } else if self.debug && inner.services.is_some() {
                        OverlayReason::DiagnosticOnly
                    } else {
                        OverlayReason::Stopped
                    })
                });
            View {
                discord: self.discord.load(Ordering::Relaxed),
                overlay: overlay_status.route == Some(OverlayRoute::Xsoverlay)
                    && overlay_status.ready,
                overlay_mode: inner
                    .services
                    .as_ref()
                    .map_or(c.overlay_mode, |s| s.overlay_mode),
                overlay_anchor: c.overlay_anchor,
                overlay_x: c.overlay_x,
                overlay_y: c.overlay_y,
                overlay_z: c.overlay_z,
                overlay_width_m: c.overlay_width_m,
                overlay_scale: c.overlay_scale,
                overlay_rotation_deg: c.overlay_rotation_deg,
                overlay_opacity: c.overlay_opacity,
                overlay_distance_m: c.overlay_distance_m,
                overlay_status,
                running: inner.services.is_some(),
                sound_only: c.notification_sound_only,
                sound: c.notification_sound.clone(),
                volume: c.notification_volume * 100.,
                theme: c.theme,
                receive: c.receive_mode,
                client_id: if c.client_id == "YOUR_CLIENT_ID_HERE" {
                    String::new()
                } else {
                    c.client_id.clone()
                },
                secret_set: !c.client_secret.is_empty()
                    && c.client_secret != "YOUR_CLIENT_SECRET_HERE",
                redirect_uri: c.redirect_uri.clone(),
                allowlist: c.whitelist_channel_ids.join(", "),
                bot_set: !c.bot_token.is_empty(),
                bot_guild: c.bot_guild_id.clone(),
                bot_user: c.bot_user_id.clone(),
                bot_status: self.control.bot_status(),
                auto_exit: c.auto_exit_with_vr,
                recovery_policy: recovery_policy(c),
                recovery_status: self.recovery_status(inner),
                timeout: c.notification_timeout,
                max_title: c.max_title_length,
                max_content: c.max_content_length,
                message: inner.message.clone(),
                error: inner.error,
                conflict_warning: inner.conflict_warning.clone(),
                settings_revision: inner.revision,
                preview: self.preview,
                received: d.live.received,
                sent: d.live.sent,
                onboarding: c.needs_onboarding(),
                tests: d.tests.validated + d.tests.sent,
            }
        }
    }

    fn recovery_enabled(&self, inner: &Inner) -> bool {
        inner.cfg.xsoverlay_recovery
            && !self.preview
            && !self.debug
            && recovery_route_selected(inner)
    }

    fn recovery_status(&self, inner: &Inner) -> RecoveryStatus {
        let enabled = self.recovery_enabled(inner);
        let mut status = inactive_recovery_status(enabled);
        if enabled {
            if let Some(recovery) = inner.services.as_ref().and_then(|s| s.recovery.as_ref()) {
                status = *recovery.status.borrow();
            }
            if inner.recovery_paused {
                status.state = RecoveryState::Paused;
                status.next_attempt_in = None;
            } else if matches!(
                status.state,
                RecoveryState::Paused | RecoveryState::Disabled
            ) {
                status = inactive_recovery_status(true);
            }
        }
        status
    }
    /// 更新の適用前に受信を止め、止める前に動いていたかを返す。判定と停止を1回のロックで行うため、
    /// 手動の接続・停止に割り込まれない。設定を読めず受信が始まっていない状態でも成功とし（止めるものが
    /// 無い）、画面のメッセージは変えない。Call from a worker, never the GUI thread.
    pub fn pause_for_update(&self) -> UpdatePause {
        self.executor.block_on(async {
            let _dispatch = self.dispatch_lock.lock().await;
            let mut inner = self.inner.lock().await;
            let (was_running, overlay_stopped) = match inner.services.take() {
                Some(services) => (true, services.stop().await),
                None => (false, true),
            };
            self.discord.store(0, Ordering::SeqCst);
            UpdatePause {
                was_running,
                overlay_stopped: overlay_stopped && !OverlayService::native_worker_active(),
            }
        })
    }
    pub fn start_shutdown(&self) -> tokio::task::JoinHandle<()> {
        let inner = self.inner.clone();
        let dispatch_lock = self.dispatch_lock.clone();
        self.executor.spawn(async move {
            let _dispatch = dispatch_lock.lock().await;
            let mut inner = inner.lock().await;
            inner.shutting_down = true;
            if let Some(services) = inner.services.take() {
                services.stop().await;
            }
        })
    }
    /// 更新を中止したとき、止めていた受信を再開する。失敗した理由は呼び出し側が受け取る。
    pub fn resume_for_update(&self) -> Result<(), String> {
        self.executor.block_on(async {
            let _dispatch = self.dispatch_lock.lock().await;
            let mut inner = self.inner.lock().await;
            if inner.blocked {
                return Err("設定ファイルを確認してください。".to_string());
            }
            self.connect(&mut inner).await
        })
    }
    /// Call from a worker, never the GUI thread. Commands serialize against OAuth/settings changes.
    pub fn execute(&self, action: &str, patch: Patch) -> Result<View, String> {
        let request = patch.vr_request.clone();
        let result = self.executor.block_on(self.dispatch(action, patch));
        // 結果文言の反映と、返す View の作成を同じロックで行う。並行する別の操作が文言を上書きしても、
        // この呼び出しの呼び出し元には、自分の操作の文言と警告が返る。
        self.executor.block_on(async {
            let mut inner = self.inner.lock().await;
            if let Some((alive, id)) = &request {
                let sync = self.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
                if !alive.load(Ordering::SeqCst) || sync.vr_generation != *id {
                    return Err("古いVR操作を破棄しました。".into());
                }
            }
            let result = match result {
                Ok(reply) => {
                    inner.message = reply.message;
                    inner.error = reply.warning;
                    inner.conflict_warning = reply.conflict_warning;
                    Ok(self.view_of(&inner))
                }
                Err(msg) => {
                    inner.message = msg.clone();
                    inner.error = true;
                    inner.conflict_warning = None;
                    Err(msg)
                }
            };
            if matches!(action, "save" | "pause_recovery" | "resume_recovery")
                && let Some(tx) = inner.services.as_ref().and_then(|s| s.vr_views.as_ref())
            {
                let _ = tx.send(vr_settings_snapshot(&self.view_of(&inner), None, false));
            }
            result
        })
    }
    async fn dispatch(&self, action: &str, patch: Patch) -> Result<Reply, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        let mut inner = self.inner.lock().await;
        let request = patch.vr_request.clone();
        if let Some((alive, generation)) = &patch.vr_request {
            let sync = self.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
            if !alive.load(Ordering::SeqCst) || sync.vr_generation != *generation {
                return Err("古いVR操作を破棄しました。".into());
            }
        }
        let source = patch.edit_source.unwrap_or(EditSource::Desktop);
        let saved_generation = {
            let sync = self.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
            match source {
                EditSource::Desktop => sync.desktop_generation,
                EditSource::Vr => patch
                    .vr_request
                    .as_ref()
                    .map_or(sync.vr_generation, |(_, id)| *id),
            }
        };
        if inner.blocked {
            return Err("設定ファイルを確認してください。復号失敗時の上書きは行いません。".into());
        }
        match action {
            "save" => {
                let mut c = if !self.preview && self.path.exists() {
                    config::setup_defaults(&self.path)
                        .map_err(|_| "設定を読み込めません。保存は中止しました。")?
                } else {
                    inner.cfg.clone()
                };
                let source = patch.edit_source.unwrap_or(EditSource::Desktop);
                let current_saved = SettingsValues::from_config(&c);
                let incoming_shared = shared_patch_from_runtime_patch(&patch);
                let other_unsaved = self.other_unsaved_draft(source);
                let mut conflict_report = if let Some(base) = patch.base_values.as_ref() {
                    resolve_save_conflicts(
                        source,
                        base,
                        &current_saved,
                        &incoming_shared,
                        other_unsaved.as_ref(),
                    )
                } else {
                    resolve_save_conflicts(
                        source,
                        &current_saved,
                        &current_saved,
                        &incoming_shared,
                        other_unsaved.as_ref(),
                    )
                };
                // Reserved VR requests carry only explicitly edited fields, including
                // a return to the base value while an older save is still in flight.
                if patch.vr_request.is_some() {
                    conflict_report.effective_patch = incoming_shared;
                }
                let mut effective_patch = patch;
                apply_effective_shared_patch(
                    &mut effective_patch,
                    &conflict_report.effective_patch,
                );
                apply_patch(&mut c, effective_patch);
                if self.preview {
                    let mut validation = c.clone();
                    validation.client_id = "123".into();
                    validation.client_secret = "preview-only".into();
                    validation.validate().map_err(String::from)?;
                } else {
                    c.validate().map_err(String::from)?;
                }
                let revision = inner.revision;
                drop(inner);
                let sound = c.notification_sound.clone();
                #[cfg(test)]
                let probe = self.sound_probe.lock().unwrap().take();
                tokio::task::spawn_blocking(move || {
                    #[cfg(test)]
                    if let Some(probe) = probe {
                        probe()?;
                    }
                    audio::validate_local_sound_file(&sound)
                })
                .await
                .map_err(|_| "通知音の検証処理に失敗しました。")?
                .map_err(String::from)?;
                let config_directory = self.config_directory()?;
                #[cfg(test)]
                {
                    let barrier = self.save_barrier.lock().unwrap().take();
                    if let Some((ready, resume)) = barrier {
                        let _ = ready.send(());
                        let _ = resume.await;
                    }
                }
                let mut inner = self.inner.lock().await;
                if inner.revision != revision {
                    return Err("設定が変更されました。もう一度保存してください。".into());
                }
                self.with_current_vr_request(&request, || ())?;
                let running = inner.services.is_some();
                // New receivers mean a new Discord session, which Discord delays after repeated
                // connections. Switching only the overlay route keeps the current one.
                let keep_receivers = running && receivers_unchanged(&inner.cfg, &c);
                if !keep_receivers {
                    drop(inner);
                    let sound = c.notification_sound.clone();
                    let directory = config_directory.join("sound-cache");
                    tokio::task::spawn_blocking(move || audio::prepare_sound(&sound, &directory))
                        .await
                        .map_err(|_| "音声の検証処理に失敗しました。")?
                        .map_err(String::from)?;
                    inner = self.inner.lock().await;
                    if inner.revision != revision {
                        return Err("設定が変更されました。もう一度保存してください。".into());
                    }
                    self.with_current_vr_request(&request, || ())?;
                    // Await old OAuth tasks before replacing credentials while keeping OverlayService alive.
                    if let Some(s) = &mut inner.services {
                        if matches!(c.overlay_mode, OverlayMode::Native | OverlayMode::Disabled) {
                            s.detach_recovery_into_tasks();
                        }
                        s.stop_receivers().await;
                    }
                    self.discord.store(0, Ordering::SeqCst);
                }
                if !self.preview {
                    if std::fs::create_dir_all(config_directory).is_err() {
                        if !keep_receivers && let Some(s) = inner.services.take() {
                            s.stop().await;
                        }
                        return Err("設定フォルダーを作成できません。".into());
                    }
                    let saved = self.with_current_vr_request(&request, || {
                        #[cfg(test)]
                        if self.fail_save.load(Ordering::SeqCst) {
                            return true;
                        }
                        config::save_setup_at(&self.path, &c)
                            .inspect_err(|error| {
                                // Not the error text: it may describe settings.
                                eprintln!(
                                    "config save failed: kind={:?} os_error={:?}",
                                    error.kind(),
                                    error.raw_os_error()
                                );
                            })
                            .is_err()
                    });
                    let save_failed = match saved {
                        Ok(failed) => failed,
                        Err(error) => {
                            if running && !keep_receivers {
                                self.restart_receivers(&mut inner).await?;
                            }
                            return Err(error);
                        }
                    };
                    if save_failed {
                        if !keep_receivers {
                            if let Some(s) = inner.services.take() {
                                s.stop().await;
                            }
                            return Err(
                                "設定を保存できません。既存設定は維持し、受信を停止しました。"
                                    .into(),
                            );
                        }
                        return Err("設定を保存できません。".into());
                    }
                    if !keep_receivers {
                        c = match config::setup_defaults(&self.path) {
                            Ok(config) => config,
                            Err(_) => {
                                if let Some(s) = inner.services.take() {
                                    s.stop().await;
                                }
                                return Err("保存した設定を読み込めません。".into());
                            }
                        };
                    }
                }
                inner.cfg = c;
                self.notification_timeout
                    .store(inner.cfg.notification_timeout.to_bits(), Ordering::Relaxed);
                inner.revision = inner.revision.wrapping_add(1);
                self.clear_unsaved_draft(source, saved_generation);
                if !inner.cfg.xsoverlay_recovery {
                    inner.recovery_paused = false;
                }
                if !keep_receivers {
                    self.control.configure(&inner.cfg);
                    self.sound_only
                        .store(inner.cfg.notification_sound_only, Ordering::SeqCst);
                }
                let saved = if self.preview {
                    "測定用の変更を反映しました。保存・外部送信なし。"
                } else {
                    "設定を保存しました。"
                };
                // 保存はここまでで完了している。再接続の失敗で保存まで失敗扱いにしない。
                let reconnect = if running {
                    let policy = recovery_policy(&inner.cfg);
                    let paused = inner.recovery_paused;
                    let mode = inner.cfg.overlay_mode;
                    let live_config = inner.cfg.clone();
                    if let Some(services) = &mut inner.services {
                        services.overlay_mode = mode;
                        if !self.debug {
                            if matches!(mode, OverlayMode::Native | OverlayMode::Disabled) {
                                services.stop_recovery().await;
                            }
                            services.configure_recovery(policy, paused, mode);
                            if let Some(overlay) = &services.overlay {
                                overlay.configure(&live_config);
                            }
                        }
                    }
                    if !keep_receivers {
                        self.restart_receivers(&mut inner).await
                    } else {
                        Ok(())
                    }
                } else {
                    Ok(())
                };
                Ok(saved_reply_with_conflict(
                    saved,
                    conflict_report.warning_message(),
                    reconnect,
                ))
            }
            "onboarding" => {
                // 旧設定の移行に失敗して設定ファイルが無いときは、ここでファイルを作らない。作ると次回以降
                // 「設定がある」とみなされ、旧設定を取り込む再試行が行われなくなる。この起動中だけ閉じる。
                let keep_migration_retry = inner.migration_failed && !self.path.exists();
                if !self.preview && !keep_migration_retry {
                    config::complete_onboarding_at(&self.path).map_err(
                        |_| "初回案内の完了を保存できませんでした。保存先を確認してください。",
                    )?;
                }
                inner.cfg.onboarding_completed = Some(true);
                Ok("初回案内を完了しました。".into())
            }
            "connect" => {
                self.connect(&mut inner).await?;
                Ok(
                    "接続を開始しました。Discord側の認証画面が開いた場合は確認してください。"
                        .into(),
                )
            }
            "pause" => {
                if let Some(s) = inner.services.take() {
                    s.stop().await;
                }
                self.discord.store(0, Ordering::SeqCst);
                Ok("通知受信を停止しました。".into())
            }
            "pause_recovery" => self.pause_recovery(&mut inner),
            "resume_recovery" => self.resume_recovery(&mut inner),
            "restart_xsoverlay" => self.restart_xsoverlay(&mut inner),
            "test" => {
                let s = inner
                    .services
                    .as_ref()
                    .filter(|s| s.overlay_status().is_some_and(|status| status.ready))
                    .ok_or("通知オーバーレイに接続してから試してください。")?;
                let sound = inner.cfg.notification_sound.clone();
                let directory = self.config_directory()?.join("sound-cache");
                let sound =
                    tokio::task::spawn_blocking(move || audio::prepare_sound(&sound, &directory))
                        .await
                        .map_err(|_| "音声変換に失敗しました。")?
                        .map_err(String::from)?;
                if s.sender
                    .with_trace(self.diagnostics.trace(Source::OverlayTest))
                    .send_notification(
                        "DiToVR",
                        "これはテスト通知です",
                        None,
                        &sound,
                        inner.cfg.notification_volume,
                        inner.cfg.notification_timeout,
                    )
                    .await
                {
                    Ok("テスト通知を送信キューに追加しました。VRで確認してください。".into())
                } else {
                    Err("送信キューへ追加できませんでした。接続を確認してください。".into())
                }
            }
            "preview_overlay" => {
                if inner.cfg.notification_sound_only {
                    return Err("通知音のみの設定では配置プレビューを表示できません。".into());
                }
                if !matches!(
                    inner.cfg.overlay_mode,
                    OverlayMode::Auto | OverlayMode::Native
                ) {
                    return Err(
                        "配置プレビューには通知の表示方式を自動または独自にしてください。".into(),
                    );
                }
                overlay_placement(&inner.cfg, Some(0), Some(0)).map_err(String::from)?;
                let s = inner
                    .services
                    .as_ref()
                    .filter(|s| {
                        s.overlay_status().is_some_and(|status| {
                            status.route == Some(OverlayRoute::Native) && status.ready
                        })
                    })
                    .ok_or("独自オーバーレイに接続してからプレビューしてください。")?;
                if s.sender
                    .send_notification(
                        PREVIEW_NOTIFICATION_TITLE,
                        PREVIEW_NOTIFICATION_BODY,
                        None,
                        "",
                        0.0,
                        inner.cfg.notification_timeout,
                    )
                    .await
                {
                    Ok("オーバーレイの位置プレビューを表示しました。".into())
                } else {
                    Err("プレビューを表示できませんでした。接続を確認してください。".into())
                }
            }
            "audition" => {
                let mut c = inner.cfg.clone();
                apply_patch(&mut c, patch);
                drop(inner);
                tokio::task::spawn_blocking(move || {
                    crate::audio::audition(&c.notification_sound, c.notification_volume)
                })
                .await
                .map_err(|_| "音の再生処理に失敗しました。")??;
                Ok("このPCでの再生処理が完了しました。VRへの送信はありません。".into())
            }
            "diagnose" => {
                let mut c = inner.cfg.clone();
                c.log_message_content = false;
                drop(inner);
                let http = http_client()?;
                let (sender, rx) =
                    vr::create_diagnostic_channel(http.clone(), self.sound_only.clone());
                let task = tokio::spawn(vr::receive_diagnostic_loop(rx));
                let mut notifier = DiscordRPCNotifier::new(c, sender, http)
                    .with_notification_timeout(self.notification_timeout.clone())
                    .with_trace(self.diagnostics.trace(Source::Simulation));
                notifier.inject_test_notification(false, "1").await;
                // 送信側（notifier 内）を閉じると、受信ループはキューを処理し終えて自然に終了する。
                drop(notifier);
                task.await
                    .map_err(|_| "模擬受信の検証処理が中断されました。")?;
                Ok("模擬受信を共通Coreで検証しました。実受信・VR送信とは別に集計します。".into())
            }
            _ => Err("未対応の操作です。".into()),
        }
    }
    fn pause_recovery(&self, inner: &mut Inner) -> Result<Reply, String> {
        self.send_recovery_command(inner, Command::Pause, "自動復旧の一時停止を要求しました。")
    }

    fn resume_recovery(&self, inner: &mut Inner) -> Result<Reply, String> {
        self.send_recovery_command(inner, Command::Resume, "自動復旧の再開を要求しました。")
    }

    fn restart_xsoverlay(&self, inner: &mut Inner) -> Result<Reply, String> {
        self.send_recovery_command(
            inner,
            Command::RestartNow,
            "XSOverlay の起動を要求しました。",
        )
    }

    fn send_recovery_command(
        &self,
        inner: &mut Inner,
        command: Command,
        message: &'static str,
    ) -> Result<Reply, String> {
        let recovery = inner
            .services
            .as_ref()
            .and_then(|services| services.recovery.as_ref())
            .filter(|_| self.recovery_enabled(inner))
            .ok_or("通知受信中に XSOverlay の自動復旧を有効にしてください。")?;
        let send_error = "XSOverlay の自動復旧に操作を送信できませんでした。";
        match command {
            Command::Pause | Command::Resume => {
                let paused = command == Command::Pause;
                recovery.pause.send(paused).map_err(|_| send_error)?;
                inner.recovery_paused = paused;
            }
            Command::RestartNow => {
                if inner.recovery_paused {
                    return Err(
                        "自動復旧の一時停止中は起動できません。先に再開してください。".into(),
                    );
                }
                let routing = inner
                    .services
                    .as_ref()
                    .and_then(|services| services.overlay.as_ref().map(|overlay| &overlay.routing));
                let request =
                    supervisor::RestartRequest::capture(recovery.pause.subscribe(), routing)
                        .ok_or(send_error)?;
                recovery.restart.try_send(request).map_err(|_| send_error)?;
            }
        }
        Ok(message.into())
    }

    fn config_directory(&self) -> Result<&Path, &'static str> {
        self.path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or("設定の保存先を確認できません。")
    }

    async fn connect(&self, inner: &mut Inner) -> Result<(), String> {
        if inner.shutting_down {
            return Err("終了処理中です。".into());
        }
        if self.preview {
            return Err("測定モードでは外部サービスに接続しません。".into());
        }
        #[cfg(test)]
        if !self.offline_receive {
            return Err("実サービスへの接続はテストでは無効です。".into());
        }
        if inner.services.is_some() {
            return Ok(());
        }
        inner.cfg.validate().map_err(String::from)?;
        let directory = self.config_directory()?.join("sound-cache");
        #[cfg(test)]
        let offline_receive = self.offline_receive;
        #[cfg(not(test))]
        let offline_receive = false;
        let instance = Instance::acquire(!offline_receive)?;
        let mut c = config::load_from_path(&self.path, true)
            .map_err(|_| "設定を読み込めません。先に保存してください。")?;
        c.log_message_content = false;
        let sound = c.notification_sound.clone();
        c.notification_sound =
            tokio::task::spawn_blocking(move || audio::prepare_sound(&sound, &directory))
                .await
                .map_err(|_| "音声変換に失敗しました。")?
                .map_err(String::from)?;
        self.control.configure(&c);
        let http = http_client()?;
        let mut overlay_tasks = Vec::new();
        #[cfg(test)]
        let mut fake_queue = None;
        let vr_alive = Arc::new(AtomicBool::new(true));
        let (sender, overlay, vr_views) = if self.debug || offline_receive {
            let (sender, rx) = vr::create_diagnostic_channel(http.clone(), self.sound_only.clone());
            if !offline_receive {
                overlay_tasks.push(tokio::spawn(vr::receive_diagnostic_loop(rx)));
            } else {
                #[cfg(test)]
                {
                    fake_queue = Some(rx);
                }
            }
            (sender, None, None)
        } else {
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let (view_tx, view_rx) = mpsc::unbounded_channel();
            let store_managed = crate::update::store_managed();
            let (sender, overlay) = OverlayService::start_with_audio(
                c.clone(),
                http.clone(),
                self.sound_only.clone(),
                crate::audio::play_notification,
                store_managed,
                self.vr_input_sender(cmd_tx, vr_alive.clone()),
                view_rx,
                self.vr_command_wait.clone(),
            );
            let initial_page =
                SettingsPage::new(SettingsValues::from_config(&c), self.recovery_status(inner));
            // Spawn outside services.tasks so a SaveSettings command can restart Services
            // without self-aborting. Dropping OverlayService closes cmd_tx and stops this task.
            tokio::spawn(run_vr_settings_commands(
                self.clone(),
                initial_page,
                cmd_rx,
                view_tx.clone(),
                vr_alive.clone(),
            ));
            (sender, Some(overlay), Some(view_tx))
        };
        let tasks = self.start_receivers(&c, &sender, http, offline_receive);
        let mut services = Services {
            vr_alive,
            draft_sync: self.draft_sync.clone(),
            #[cfg(test)]
            fake_overlay_instance: Arc::new(()),
            #[cfg(test)]
            fake_queue,
            #[cfg(test)]
            fake_notifier_config: c.clone(),
            sender,
            overlay,
            overlay_mode: c.overlay_mode,
            recovery: None,
            vr_views,
            tasks,
            overlay_tasks,
            _instance: instance,
        };
        if !self.debug {
            services.configure_recovery(recovery_policy(&c), inner.recovery_paused, c.overlay_mode);
        }
        inner.services = Some(services);
        if let Some(tx) = inner.services.as_ref().and_then(|s| s.vr_views.as_ref()) {
            let _ = tx.send(vr_settings_snapshot(&self.view_of(inner), None, false));
        }
        Ok(())
    }

    fn start_receivers(
        &self,
        c: &Config,
        sender: &XsOverlaySender,
        http: reqwest::Client,
        offline_receive: bool,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let mut tasks = Vec::new();
        if !offline_receive {
            let mut notifier = DiscordRPCNotifier::new(c.clone(), sender.clone(), http.clone())
                .with_status(self.discord.clone())
                .with_receive_control(self.control.clone(), self.whitelist.clone())
                .with_notification_timeout(self.notification_timeout.clone())
                .with_trace(self.diagnostics.trace(Source::Live));
            tasks.push(tokio::spawn(async move {
                notifier.start().await;
            }));
            if c.receive_mode == ReceiveMode::Auto {
                tasks.push(tokio::spawn(presence::run(
                    c.clone(),
                    http,
                    self.control.clone(),
                )));
            }
        }
        // --debug は XSOverlay・SteamVR に連動しない受信テスト専用。VR 終了による自動終了は行わない。
        if c.auto_exit_with_vr && !self.debug && !offline_receive {
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let exit = self.exit.clone();
            tasks.push(tokio::spawn(system::steamvr_monitor_loop(tx)));
            tasks.push(tokio::spawn(async move {
                if rx.recv().await.is_some() {
                    exit.store(true, Ordering::SeqCst);
                }
            }));
        }
        tasks
    }

    async fn restart_receivers(&self, inner: &mut Inner) -> Result<(), String> {
        let result = async {
            let mut c = config::load_from_path(&self.path, true)
                .map_err(|_| "設定を読み込めません。先に保存してください。")?;
            c.log_message_content = false;
            let directory = self.config_directory()?.join("sound-cache");
            let sound = c.notification_sound.clone();
            c.notification_sound =
                tokio::task::spawn_blocking(move || audio::prepare_sound(&sound, &directory))
                    .await
                    .map_err(|_| "音声変換に失敗しました。")?
                    .map_err(String::from)?;
            let http = http_client()?;
            #[cfg(test)]
            let offline_receive = self.offline_receive;
            #[cfg(not(test))]
            let offline_receive = false;
            let services = inner
                .services
                .as_mut()
                .ok_or("受信サービスが停止しています。")?;
            services.tasks = self.start_receivers(&c, &services.sender, http, offline_receive);
            #[cfg(test)]
            {
                services.fake_notifier_config = c;
            }
            Ok(())
        }
        .await;
        if result.is_err()
            && let Some(services) = inner.services.take()
        {
            services.stop().await;
        }
        result
    }
}

async fn run_vr_settings_commands(
    runtime: Runtime,
    mut page: SettingsPage,
    mut cmd_rx: mpsc::UnboundedReceiver<SettingsCommand>,
    view_tx: mpsc::UnboundedSender<SettingsSnapshot>,
    alive: Arc<AtomicBool>,
) {
    while let Some(command) = cmd_rx.recv().await {
        if !alive.load(Ordering::SeqCst) {
            break;
        }
        let request_id = if let SettingsCommand::Request(request) = &command {
            Some(request.id)
        } else {
            None
        };
        let runtime_worker = runtime.clone();
        let candidate_page = page.clone();
        let worker_alive = alive.clone();
        let result = tokio::task::spawn_blocking(move || match command {
            SettingsCommand::Request(request) => {
                // After a timeout an action may supersede a queued auto-save.
                // Persist its accumulated edits before performing the action.
                if !matches!(request.command, SettingsCommand::SaveSettings(_))
                    && !request.pending_save.is_empty()
                {
                    let mut patch = Patch::from(request.pending_save);
                    patch.edit_source = Some(EditSource::Vr);
                    patch.base_values = Some(request.base.clone());
                    patch.vr_request = Some((worker_alive.clone(), request.id));
                    runtime_worker.execute("save", patch)?;
                }
                let (action, mut patch) = match request.command {
                    SettingsCommand::SaveSettings(patch) => ("save", Patch::from(patch)),
                    SettingsCommand::PauseRecovery => ("pause_recovery", Patch::default()),
                    SettingsCommand::ResumeRecovery => ("resume_recovery", Patch::default()),
                    SettingsCommand::RestartXsOverlay => ("restart_xsoverlay", Patch::default()),
                    SettingsCommand::TestNotification => ("test", Patch::default()),
                    SettingsCommand::PreviewOverlay => ("preview_overlay", Patch::default()),
                    SettingsCommand::Request(_) => return Err("不正なVR操作です。".into()),
                };
                patch.edit_source = Some(EditSource::Vr);
                patch.base_values = Some(request.base);
                patch.vr_request = Some((worker_alive, request.id));
                runtime_worker.execute(action, patch)
            }
            command => dispatch_page_command(&runtime_worker, &candidate_page, command),
        })
        .await
        .unwrap_or_else(|_| Err("VR操作処理に失敗しました。".into()));
        if !alive.load(Ordering::SeqCst) {
            break;
        }
        if let Some(id) = request_id {
            let sync = runtime.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
            if sync.vr_generation != id {
                continue;
            }
        }
        let error = result.as_ref().err().cloned();
        let view = match result {
            Ok(view) => view,
            Err(_) => {
                let inner = runtime.inner.lock().await;
                runtime.view_of(&inner)
            }
        };
        let mut snapshot = vr_settings_snapshot(&view, error, true);
        snapshot.response_id = request_id;
        page = page.with_saved_snapshot(
            snapshot.revision,
            snapshot.values.clone(),
            snapshot.recovery_status,
            snapshot.warning.clone(),
        );
        if let Some(id) = request_id {
            let mut sync = runtime.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
            if sync.vr_generation == id {
                sync.vr_inflight = None;
                sync.vr_unsaved = None;
                if let Some(gate) = &sync.update_gate {
                    gate.set_vr_editing(false);
                }
            }
        }
        let _ = view_tx.send(snapshot);
    }
}

fn vr_settings_snapshot(
    view: &View,
    error: Option<String>,
    command_response: bool,
) -> SettingsSnapshot {
    SettingsSnapshot {
        values: SettingsValues::from(view),
        revision: view.settings_revision,
        recovery_status: view.recovery_status,
        warning: view.conflict_warning.clone(),
        error,
        command_response,
        response_id: None,
    }
}

fn recovery_route_selected(inner: &Inner) -> bool {
    if let Some(status) = inner.services.as_ref().and_then(Services::overlay_status) {
        return status.route == Some(OverlayRoute::Xsoverlay);
    }
    match inner.cfg.overlay_mode {
        OverlayMode::Xsoverlay => true,
        OverlayMode::Auto | OverlayMode::Native | OverlayMode::Disabled => false,
    }
}

fn recovery_policy(config: &Config) -> RecoveryPolicy {
    RecoveryPolicy {
        generation: 0,
        enabled: config.xsoverlay_recovery,
        only_while_steamvr: config.xsoverlay_recovery_only_while_steamvr,
        restart_delay: Duration::from_secs(config.xsoverlay_recovery_delay_secs.into()),
        max_restarts: config.xsoverlay_recovery_max_restarts,
    }
}

fn inactive_recovery_status(enabled: bool) -> RecoveryStatus {
    RecoveryStatus {
        state: if enabled {
            RecoveryState::Idle
        } else {
            RecoveryState::Disabled
        },
        restarts: 0,
        next_attempt_in: None,
    }
}

#[cfg(test)]
fn only_recovery_changed(previous: &Config, next: &Config) -> bool {
    ditovr_core::config::schema::only_recovery_changed(previous, next)
}

#[cfg(test)]
fn only_live_changed(previous: &Config, next: &Config) -> bool {
    ditovr_core::config::schema::only_live_changed(previous, next)
}

fn receivers_unchanged(previous: &Config, next: &Config) -> bool {
    ditovr_core::config::schema::receivers_unchanged(previous, next)
}

fn apply_patch(c: &mut Config, p: Patch) {
    if let Some(mode) = p.overlay_mode {
        c.overlay_mode = mode;
    }
    if let Some(v) = p.overlay_anchor {
        c.overlay_anchor = v;
    }
    if let Some(v) = p.overlay_x {
        c.overlay_x = v;
    }
    if let Some(v) = p.overlay_y {
        c.overlay_y = v;
    }
    if let Some(v) = p.overlay_z {
        c.overlay_z = v;
    }
    if let Some(v) = p.overlay_width_m {
        c.overlay_width_m = v;
    }
    if let Some(v) = p.overlay_scale {
        c.overlay_scale = v;
    }
    if let Some(v) = p.overlay_rotation_deg {
        c.overlay_rotation_deg = v;
    }
    if let Some(v) = p.overlay_opacity {
        c.overlay_opacity = v;
    }
    if let Some(v) = p.overlay_distance_m {
        c.overlay_distance_m = v;
    }
    if let Some(v) = p.sound_only {
        c.notification_sound_only = v;
    }
    if let Some(v) = p.sound {
        c.notification_sound = v;
    }
    if let Some(v) = p.volume {
        c.notification_volume = v / 100.;
    }
    if let Some(v) = p.theme {
        c.theme = v;
    }
    if let Some(v) = p.receive {
        c.receive_mode = v;
    }
    if let Some(v) = p.client_id {
        c.client_id = v.trim().into();
    }
    if let Some(v) = p.secret.filter(|v| !v.trim().is_empty()) {
        c.client_secret = v.trim().into();
    }
    if let Some(v) = p.redirect_uri {
        c.redirect_uri = v.trim().into();
    }
    if let Some(v) = p.allowlist {
        c.whitelist_channel_ids = v
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect();
    }
    if let Some(v) = p.bot_token.filter(|v| !v.trim().is_empty()) {
        c.bot_token = v.trim().strip_prefix("Bot ").unwrap_or(v.trim()).into();
    }
    if let Some(v) = p.bot_guild {
        c.bot_guild_id = v.trim().into();
    }
    if let Some(v) = p.bot_user {
        c.bot_user_id = v.trim().into();
    }
    if let Some(v) = p.auto_exit {
        c.auto_exit_with_vr = v;
    }
    if let Some(v) = p.xsoverlay_recovery {
        c.xsoverlay_recovery = v;
    }
    if let Some(v) = p.xsoverlay_recovery_only_while_steamvr {
        c.xsoverlay_recovery_only_while_steamvr = v;
    }
    if let Some(v) = p.xsoverlay_recovery_delay_secs {
        c.xsoverlay_recovery_delay_secs = v;
    }
    if let Some(v) = p.xsoverlay_recovery_max_restarts {
        c.xsoverlay_recovery_max_restarts = v;
    }
    if let Some(v) = p.timeout {
        c.notification_timeout = v;
    }
    if let Some(v) = p.max_title {
        c.max_title_length = v;
    }
    if let Some(v) = p.max_content {
        c.max_content_length = v;
    }
}
fn shared_patch_from_runtime_patch(patch: &Patch) -> SettingsPatch {
    SettingsPatch {
        overlay_mode: patch.overlay_mode,
        overlay_anchor: patch.overlay_anchor,
        overlay_x: patch.overlay_x,
        overlay_y: patch.overlay_y,
        overlay_z: patch.overlay_z,
        overlay_width_m: patch.overlay_width_m,
        overlay_scale: patch.overlay_scale,
        overlay_rotation_deg: patch.overlay_rotation_deg,
        overlay_opacity: patch.overlay_opacity,
        overlay_distance_m: patch.overlay_distance_m,
        notification_sound_only: patch.sound_only,
        notification_volume: patch.volume.map(|v| v / 100.0),
        notification_timeout: patch.timeout,
        max_title_length: patch.max_title,
        max_content_length: patch.max_content,
        xsoverlay_recovery: patch.xsoverlay_recovery,
        xsoverlay_recovery_only_while_steamvr: patch.xsoverlay_recovery_only_while_steamvr,
        xsoverlay_recovery_delay_secs: patch.xsoverlay_recovery_delay_secs,
        xsoverlay_recovery_max_restarts: patch.xsoverlay_recovery_max_restarts,
        auto_exit_with_vr: patch.auto_exit,
    }
}

fn apply_effective_shared_patch(patch: &mut Patch, effective: &SettingsPatch) {
    patch.overlay_mode = effective.overlay_mode;
    patch.overlay_anchor = effective.overlay_anchor;
    patch.overlay_x = effective.overlay_x;
    patch.overlay_y = effective.overlay_y;
    patch.overlay_z = effective.overlay_z;
    patch.overlay_width_m = effective.overlay_width_m;
    patch.overlay_scale = effective.overlay_scale;
    patch.overlay_rotation_deg = effective.overlay_rotation_deg;
    patch.overlay_opacity = effective.overlay_opacity;
    patch.overlay_distance_m = effective.overlay_distance_m;
    patch.sound_only = effective.notification_sound_only;
    patch.volume = effective.notification_volume.map(|v| v * 100.0);
    patch.timeout = effective.notification_timeout;
    patch.max_title = effective.max_title_length;
    patch.max_content = effective.max_content_length;
    patch.xsoverlay_recovery = effective.xsoverlay_recovery;
    patch.xsoverlay_recovery_only_while_steamvr = effective.xsoverlay_recovery_only_while_steamvr;
    patch.xsoverlay_recovery_delay_secs = effective.xsoverlay_recovery_delay_secs;
    patch.xsoverlay_recovery_max_restarts = effective.xsoverlay_recovery_max_restarts;
    patch.auto_exit = effective.auto_exit_with_vr;
}

impl From<&View> for SettingsValues {
    fn from(view: &View) -> Self {
        Self {
            overlay_mode: view.overlay_mode,
            overlay_anchor: view.overlay_anchor,
            overlay_x: view.overlay_x,
            overlay_y: view.overlay_y,
            overlay_z: view.overlay_z,
            overlay_width_m: view.overlay_width_m,
            overlay_scale: view.overlay_scale,
            overlay_rotation_deg: view.overlay_rotation_deg,
            overlay_opacity: view.overlay_opacity,
            overlay_distance_m: view.overlay_distance_m,
            notification_sound_only: view.sound_only,
            notification_volume: view.volume / 100.0,
            notification_timeout: view.timeout,
            max_title_length: view.max_title,
            max_content_length: view.max_content,
            xsoverlay_recovery: view.recovery_policy.enabled,
            xsoverlay_recovery_only_while_steamvr: view.recovery_policy.only_while_steamvr,
            xsoverlay_recovery_delay_secs: view.recovery_policy.restart_delay.as_secs() as u32,
            xsoverlay_recovery_max_restarts: view.recovery_policy.max_restarts,
            auto_exit_with_vr: view.auto_exit,
            notification_sound_configured: !view.sound.is_empty(),
        }
    }
}

impl From<SettingsPatch> for Patch {
    fn from(patch: SettingsPatch) -> Self {
        Self {
            overlay_mode: patch.overlay_mode,
            overlay_anchor: patch.overlay_anchor,
            overlay_x: patch.overlay_x,
            overlay_y: patch.overlay_y,
            overlay_z: patch.overlay_z,
            overlay_width_m: patch.overlay_width_m,
            overlay_scale: patch.overlay_scale,
            overlay_rotation_deg: patch.overlay_rotation_deg,
            overlay_opacity: patch.overlay_opacity,
            overlay_distance_m: patch.overlay_distance_m,
            sound_only: patch.notification_sound_only,
            volume: patch.notification_volume.map(|v| v * 100.0),
            timeout: patch.notification_timeout,
            max_title: patch.max_title_length,
            max_content: patch.max_content_length,
            xsoverlay_recovery: patch.xsoverlay_recovery,
            xsoverlay_recovery_only_while_steamvr: patch.xsoverlay_recovery_only_while_steamvr,
            xsoverlay_recovery_delay_secs: patch.xsoverlay_recovery_delay_secs,
            xsoverlay_recovery_max_restarts: patch.xsoverlay_recovery_max_restarts,
            auto_exit: patch.auto_exit_with_vr,
            edit_source: Some(EditSource::Vr),
            ..Self::default()
        }
    }
}

impl SettingsHost for Runtime {
    type View = View;

    fn execute_command(&self, command: SettingsCommand) -> Result<Self::View, String> {
        match command {
            SettingsCommand::Request(_) => {
                Err("VR操作は予約済みワーカーから実行してください。".into())
            }
            SettingsCommand::SaveSettings(patch) => self.execute("save", patch.into()),
            SettingsCommand::PauseRecovery => self.execute("pause_recovery", Patch::default()),
            SettingsCommand::ResumeRecovery => self.execute("resume_recovery", Patch::default()),
            SettingsCommand::RestartXsOverlay => {
                self.execute("restart_xsoverlay", Patch::default())
            }
            SettingsCommand::TestNotification => self.execute("test", Patch::default()),
            SettingsCommand::PreviewOverlay => self.execute("preview_overlay", Patch::default()),
        }
    }

    fn save_settings_with_base(
        &self,
        base: &SettingsValues,
        patch: SettingsPatch,
    ) -> Result<Self::View, String> {
        let mut runtime_patch: Patch = patch.into();
        runtime_patch.edit_source = Some(EditSource::Vr);
        runtime_patch.base_values = Some(base.clone());
        self.execute("save", runtime_patch)
    }

    /// VR 側の未保存編集差分を共有し、接続済みの UpdateGate に反映する。
    fn publish_vr_draft(&self, unsaved: Option<SettingsPatch>) {
        let mut sync = self.draft_sync.lock().unwrap_or_else(|e| e.into_inner());
        let next = unsaved.filter(|patch| !patch.is_empty());
        let editing = next.is_some();
        if sync
            .update_gate
            .as_ref()
            .is_some_and(|gate| gate.set_vr_editing(editing))
        {
            return;
        }
        sync.vr_generation += 1;
        sync.vr_unsaved = next;
    }
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .build()
        .map_err(|_| "HTTP接続を準備できません。".into())
}
// 実接続は1プロセスだけ。
struct Instance(usize);
impl Instance {
    fn acquire(named: bool) -> Result<Self, String> {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError},
            System::Threading::CreateMutexW,
        };
        let name_wide: Vec<u16> = "Local\\DiToVR-Live\0".encode_utf16().collect();
        let name_ptr = if named {
            name_wide.as_ptr()
        } else {
            std::ptr::null()
        };
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name_ptr) };
        if handle.is_null() {
            return Err("多重接続防止を準備できません。".into());
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe { CloseHandle(handle) };
            return Err("別のDiToVRがすでに接続中です。".into());
        }
        Ok(Self(handle as usize))
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0 as _) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_drive_probe_rejects_save_without_holding_state_lock() {
        let path = std::env::temp_dir().join(format!(
            "ditovr-drive-{}.json",
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        let runtime = Runtime::at(path.clone(), true, None).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *runtime.sound_probe.lock().unwrap() = Some(Box::new(move || {
            audio::probe_local_drive(move || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                3
            })
            .map(|_| ())
        }));
        let worker = runtime.clone();
        let save = std::thread::spawn(move || worker.execute("save", Patch::default()));
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        runtime.executor.block_on(async {
            let state = tokio::time::timeout(Duration::from_millis(100), runtime.inner.lock())
                .await
                .expect("drive probe must not hold inner");
            assert_eq!(state.revision, 0);
        });
        let result = save.join().unwrap();
        release_tx.send(()).unwrap();
        assert!(result.is_err());
        assert!(!path.exists());
        runtime.executor.block_on(async {
            assert_eq!(runtime.inner.lock().await.revision, 0);
        });
    }

    #[test]
    fn service_vr_saves_keep_input_base_and_reject_superseded_sessions() {
        use ditovr_core::vr::settings_page::{
            DashboardCommandSink, SettingId, set_numeric_setting,
        };
        let directory = std::env::temp_dir().join(format!(
            "ditovr-generations-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.json");
        let cfg = Config {
            client_id: "123".into(),
            client_secret: "test-only".into(),
            ..Config::default()
        };
        config::save_setup_at(&path, &cfg).unwrap();
        let mut runtime = Runtime::at(path.clone(), true, None).unwrap();
        runtime.preview = false;
        runtime.executor.block_on(async {
            runtime.inner.lock().await.cfg = cfg;
        });
        runtime.offline_receive = true;
        runtime.execute("connect", Patch::default()).unwrap();
        let gate = Arc::new(crate::update::UpdateGate::default());
        runtime.attach_update_gate(gate.clone());
        let (tx, rx) = mpsc::unbounded_channel();
        let (views, mut responses) = mpsc::unbounded_channel();
        let alive = runtime.executor.block_on(async {
            let mut inner = runtime.inner.lock().await;
            let services = inner.services.as_mut().unwrap();
            services.vr_views = Some(views.clone());
            services.vr_alive.clone()
        });
        let sender = runtime.vr_input_sender(tx, alive.clone());
        let view = runtime.view();
        let desktop_base = SettingsValues::from(&view);
        let page = SettingsPage::new(desktop_base.clone(), view.recovery_status);
        let a = set_numeric_setting(&page, SettingId::OverlayX, 0.3).unwrap();
        assert!(gate.try_reserve());
        let first_id = sender.submit(&a.page, a.command.unwrap()).unwrap().unwrap();
        assert!(
            !gate.try_reserve(),
            "input reservation precedes worker execution"
        );
        let task = runtime.executor.spawn(run_vr_settings_commands(
            runtime.clone(),
            page.clone(),
            rx,
            views.clone(),
            alive.clone(),
        ));
        let receive_response = |responses: &mut mpsc::UnboundedReceiver<SettingsSnapshot>| {
            runtime.executor.block_on(async {
                loop {
                    let snapshot = tokio::time::timeout(Duration::from_secs(5), responses.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    if snapshot.command_response {
                        break snapshot;
                    }
                }
            })
        };
        assert_eq!(receive_response(&mut responses).response_id, Some(first_id));
        let after_vr = runtime
            .execute(
                "save",
                Patch {
                    overlay_x: Some(0.6),
                    base_values: Some(desktop_base.clone()),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert_eq!(after_vr.overlay_x, 0.6);
        assert_eq!(config::setup_defaults(&path).unwrap().overlay_x, 0.6);
        // Return to the original value before the page has seen A's response.
        // This is an explicit edit even though it equals the old base.
        let back = set_numeric_setting(&a.page, SettingId::OverlayX, 0.0).unwrap();
        sender.submit(&back.page, back.command.unwrap()).unwrap();
        assert_eq!(receive_response(&mut responses).values.overlay_x, 0.0);
        // A desktop editor opened before VR saved. Its explicit x edit must win;
        // its untouched y must preserve the saved configuration.
        let desktop = runtime
            .execute(
                "save",
                Patch {
                    overlay_x: Some(0.6),
                    overlay_y: Some(desktop_base.overlay_y),
                    base_values: Some(desktop_base),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert_eq!(desktop.overlay_x, 0.6);
        assert!(runtime.draft_sync.lock().unwrap().vr_unsaved.is_none());

        // Suspend A inside dispatch, after asynchronous validation has begun.
        // B is accepted while A waits outside the state lock. A must not reach disk,
        // publish a response, or clear B's draft after it resumes.
        let before = std::fs::read(&path).unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        *runtime.save_barrier.lock().unwrap() = Some((ready_tx, resume_rx));
        let delayed = set_numeric_setting(&page, SettingId::OverlayX, 0.35).unwrap();
        sender
            .submit(&delayed.page, delayed.command.unwrap())
            .unwrap();
        runtime.executor.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), ready_rx)
                .await
                .unwrap()
                .unwrap();
        });
        runtime.executor.block_on(async {
            let guard = tokio::time::timeout(Duration::from_millis(100), runtime.inner.lock())
                .await
                .expect("audio validation wait must not hold inner");
            drop(guard);
        });
        let newer = set_numeric_setting(&delayed.page, SettingId::OverlayY, 0.45).unwrap();
        let newest_id = sender
            .submit(&newer.page, newer.command.unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        resume_tx.send(()).unwrap();
        let saved = receive_response(&mut responses);
        assert_eq!(saved.response_id, Some(newest_id));
        assert_eq!(saved.values.overlay_x, 0.35);
        assert_eq!(saved.values.overlay_y, 0.45);
        assert_eq!(saved.revision, desktop.settings_revision + 1);

        // Hold the actor at its queue boundary: B supersedes delayed A, and an
        // older completion cannot clear B's reservation.
        drop(sender);
        runtime.executor.block_on(task).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let sender = runtime.vr_input_sender(tx, alive.clone());
        let current = runtime.view();
        let page = page.with_saved_snapshot(
            current.settings_revision,
            SettingsValues::from(&current),
            current.recovery_status,
            None,
        );
        let a = set_numeric_setting(&page, SettingId::OverlayX, 0.4).unwrap();
        let old_id = sender.submit(&a.page, a.command.unwrap()).unwrap().unwrap();
        let b = set_numeric_setting(&a.page, SettingId::OverlayY, 0.7).unwrap();
        let new_id = sender.submit(&b.page, b.command.unwrap()).unwrap().unwrap();
        runtime.clear_unsaved_draft(EditSource::Vr, old_id);
        assert!(runtime.draft_sync.lock().unwrap().vr_unsaved.is_some());
        let task = runtime.executor.spawn(run_vr_settings_commands(
            runtime.clone(),
            page.clone(),
            rx,
            views.clone(),
            alive.clone(),
        ));
        let saved = receive_response(&mut responses);
        assert_eq!(saved.response_id, Some(new_id));
        assert_eq!(saved.values.overlay_x, 0.4);
        assert_eq!(saved.values.overlay_y, 0.7);
        drop(sender);
        runtime.executor.block_on(task).unwrap();

        // An action accepted after a timeout must retain the pending save too.
        let (tx, rx) = mpsc::unbounded_channel();
        let sender = runtime.vr_input_sender(tx, alive.clone());
        let pending = set_numeric_setting(&page, SettingId::OverlayX, 0.25).unwrap();
        sender
            .submit(&pending.page, pending.command.unwrap())
            .unwrap();
        let action_id = sender
            .submit(&pending.page, SettingsCommand::PauseRecovery)
            .unwrap()
            .unwrap();
        let task = runtime.executor.spawn(run_vr_settings_commands(
            runtime.clone(),
            page.clone(),
            rx,
            views.clone(),
            alive.clone(),
        ));
        let action = receive_response(&mut responses);
        assert_eq!(action.response_id, Some(action_id));
        assert_eq!(action.values.overlay_x, 0.25);
        drop(sender);
        runtime.executor.block_on(task).unwrap();

        // A queued old-session save and action survive in a channel, but must
        // have no disk, status or response effects after service recreation.
        let (tx, rx) = mpsc::unbounded_channel();
        let sender = runtime.vr_input_sender(tx, alive.clone());
        let a = set_numeric_setting(&page, SettingId::OverlayX, 0.2).unwrap();
        sender.submit(&a.page, a.command.unwrap()).unwrap();
        sender
            .submit(&a.page, SettingsCommand::PauseRecovery)
            .unwrap();
        runtime.execute("pause", Patch::default()).unwrap();
        runtime.execute("connect", Patch::default()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let revision = runtime.view().settings_revision;
        let task = runtime.executor.spawn(run_vr_settings_commands(
            runtime.clone(),
            page,
            rx,
            views,
            alive,
        ));
        runtime.executor.block_on(task).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(runtime.view().settings_revision, revision);
        assert!(
            sender
                .submit(&a.page, SettingsCommand::TestNotification)
                .is_err()
        );
        assert!(gate.try_reserve());
        gate.release();
        runtime.execute("pause", Patch::default()).unwrap();
        drop(runtime);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn offline_overlay_survives_volume_save_and_mode_change() {
        let dir = std::env::temp_dir().join(format!(
            "ditovr-overlay-generation-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        let config = Config {
            client_id: "123".into(),
            client_secret: "fixture-secret".into(),
            ..Config::default()
        };
        config::save_setup_at(&path, &config).unwrap();
        let mut runtime = Runtime::at(path.clone(), true, None).unwrap();
        runtime.preview = false;
        runtime.offline_receive = true;
        runtime
            .executor
            .block_on(async { runtime.inner.lock().await.cfg = config });
        runtime.execute("connect", Patch::default()).unwrap();
        let generation = runtime.executor.block_on(async {
            runtime
                .inner
                .lock()
                .await
                .services
                .as_ref()
                .unwrap()
                .fake_overlay_instance
                .clone()
        });
        runtime.executor.block_on(async {
            let inner = runtime.inner.lock().await;
            let services = inner.services.as_ref().unwrap();
            assert!(
                services
                    .sender
                    .try_send_notification("before", "queued", None, "default", 0.6, 5.0)
            );
        });
        runtime
            .execute(
                "save",
                Patch {
                    volume: Some(43.0),
                    timeout: Some(8.0),
                    sound: Some("default".into()),
                    ..Patch::default()
                },
            )
            .unwrap();
        let after_volume = runtime.executor.block_on(async {
            runtime
                .inner
                .lock()
                .await
                .services
                .as_ref()
                .unwrap()
                .fake_overlay_instance
                .clone()
        });
        assert!(
            Arc::ptr_eq(&generation, &after_volume),
            "volume save replaced the overlay"
        );
        runtime.executor.block_on(async {
            let mut inner = runtime.inner.lock().await;
            let services = inner.services.as_mut().unwrap();
            assert_eq!(services.fake_notifier_config.notification_volume, 0.43);
            assert_eq!(services.fake_notifier_config.notification_timeout, 8.0);
            assert_eq!(services.fake_notifier_config.notification_sound, "default");
            assert!(
                services.fake_queue.as_mut().unwrap().try_recv().is_ok(),
                "queued notification was lost"
            );
            let mut notifier = DiscordRPCNotifier::new(
                services.fake_notifier_config.clone(),
                services.sender.clone(),
                reqwest::Client::new(),
            );
            notifier.inject_test_notification(false, "123").await;
            assert!(
                services.fake_queue.as_mut().unwrap().try_recv().is_ok(),
                "new notifier did not use retained queue"
            );
        });
        let backup = dir.join("saved-config.json");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(
            runtime
                .execute(
                    "save",
                    Patch {
                        volume: Some(50.0),
                        ..Patch::default()
                    }
                )
                .is_err()
        );
        runtime.executor.block_on(async {
            let inner = runtime.inner.lock().await;
            let services = inner.services.as_ref().unwrap();
            assert!(Arc::ptr_eq(&generation, &services.fake_overlay_instance));
            assert_eq!(services.fake_notifier_config.notification_volume, 0.43);
        });
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        runtime
            .execute(
                "save",
                Patch {
                    overlay_mode: Some(OverlayMode::Native),
                    ..Patch::default()
                },
            )
            .unwrap();
        let (after_mode, mode_after_save) = runtime.executor.block_on(async {
            let inner = runtime.inner.lock().await;
            let services = inner.services.as_ref().unwrap();
            (
                services.fake_overlay_instance.clone(),
                services.overlay_mode,
            )
        });
        assert!(
            Arc::ptr_eq(&after_volume, &after_mode),
            "mode change replaced the overlay host"
        );
        assert_eq!(mode_after_save, OverlayMode::Native);
        runtime.fail_save.store(true, Ordering::SeqCst);
        assert!(
            runtime
                .execute(
                    "save",
                    Patch {
                        volume: Some(55.0),
                        ..Patch::default()
                    }
                )
                .is_err()
        );
        assert!(
            !runtime.view().running,
            "failed non-live save must stop receiving"
        );
        assert_eq!(
            config::setup_defaults(&path).unwrap().notification_volume,
            0.43
        );
        runtime.fail_save.store(false, Ordering::SeqCst);
        runtime.execute("connect", Patch::default()).unwrap();
        runtime.execute("pause", Patch::default()).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn preview_exposes_the_policy_without_starting_recovery_or_accepting_commands() {
        let runtime = Runtime::preview_for_test();
        let view = runtime
            .execute(
                "save",
                Patch {
                    xsoverlay_recovery: Some(true),
                    xsoverlay_recovery_only_while_steamvr: Some(false),
                    xsoverlay_recovery_delay_secs: Some(5),
                    xsoverlay_recovery_max_restarts: Some(10),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert_eq!(
            view.recovery_policy,
            RecoveryPolicy {
                generation: 0,
                enabled: true,
                only_while_steamvr: false,
                restart_delay: Duration::from_secs(5),
                max_restarts: 10,
            }
        );
        assert_eq!(
            runtime.view().recovery_status.state,
            RecoveryState::Disabled
        );
        for action in ["pause_recovery", "resume_recovery", "restart_xsoverlay"] {
            assert!(runtime.execute(action, Patch::default()).is_err());
        }
    }

    #[test]
    fn recovery_only_changes_can_be_applied_without_reconnecting() {
        let previous = Config::default();
        let mut next = previous.clone();
        next.access_token = "dummy-refreshed".into();
        assert!(!only_recovery_changed(&previous, &next));
        next.xsoverlay_recovery = true;
        assert!(only_recovery_changed(&previous, &next));
        next.auto_exit_with_vr = !previous.auto_exit_with_vr;
        assert!(!only_recovery_changed(&previous, &next));
    }

    #[test]
    fn placement_changes_are_live_but_notification_and_connection_changes_reconnect() {
        let original = Config::default();
        let mut changed = original.clone();
        changed.overlay_anchor = OverlayAnchor::Left;
        changed.overlay_x = 0.2;
        changed.overlay_y = 0.3;
        changed.overlay_z = 0.1;
        changed.overlay_width_m = 0.7;
        changed.overlay_scale = 1.2;
        changed.overlay_rotation_deg = 10.0;
        changed.overlay_opacity = 0.8;
        changed.overlay_distance_m = 1.5;
        changed.xsoverlay_recovery = true;
        assert!(only_live_changed(&original, &changed));
        changed.notification_timeout = 7.0;
        assert!(only_live_changed(&original, &changed));
        changed.notification_timeout = original.notification_timeout;
        changed.max_title_length = 80;
        assert!(!only_live_changed(&original, &changed));
        changed.max_title_length = original.max_title_length;
        changed.overlay_mode = OverlayMode::Native;
        assert!(!only_live_changed(&original, &changed));
        changed.overlay_mode = original.overlay_mode;
        changed.client_id = "123".into();
        assert!(!only_live_changed(&original, &changed));
    }

    #[test]
    fn stage_s2_saving_notification_timeout_updates_live_without_restarting_receivers() {
        let dir = std::env::temp_dir().join(format!(
            "ditovr-live-timeout-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        let config = Config {
            client_id: "123".into(),
            client_secret: "fixture-secret".into(),
            notification_timeout: 5.0,
            ..Config::default()
        };
        config::save_setup_at(&path, &config).unwrap();
        let mut runtime = Runtime::at(path.clone(), true, None).unwrap();
        runtime.preview = false;
        runtime.offline_receive = true;
        runtime
            .executor
            .block_on(async { runtime.inner.lock().await.cfg = config });
        runtime.execute("connect", Patch::default()).unwrap();
        let generation = runtime.executor.block_on(async {
            runtime
                .inner
                .lock()
                .await
                .services
                .as_ref()
                .unwrap()
                .fake_overlay_instance
                .clone()
        });
        let view = runtime
            .execute(
                "save",
                Patch {
                    timeout: Some(12.0),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert_eq!(view.timeout, 12.0);
        assert_eq!(
            f64::from_bits(runtime.notification_timeout.load(Ordering::Relaxed)),
            12.0
        );
        runtime.executor.block_on(async {
            let inner = runtime.inner.lock().await;
            let services = inner.services.as_ref().unwrap();
            assert!(Arc::ptr_eq(&generation, &services.fake_overlay_instance));
            // fake_notifier_config is only replaced by restart_receivers; keeping 5.0 proves
            // receivers were NOT restarted while the shared atomic timeout updated live to 12.0.
            assert_eq!(services.fake_notifier_config.notification_timeout, 5.0);
        });
        runtime.execute("pause", Patch::default()).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    /// Regression: switching the notification route restarted the receivers, and
    /// Discord holds back a new session after repeated connections.
    #[test]
    fn switching_overlay_mode_keeps_the_discord_session_and_receiver_changes_restart_it() {
        use tokio::sync::oneshot::{self, error::TryRecvError};
        let dir = std::env::temp_dir().join(format!(
            "ditovr-mode-switch-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        let config = Config {
            client_id: "123".into(),
            client_secret: "fixture-secret".into(),
            notification_sound: "default".into(),
            notification_volume: 0.6,
            overlay_mode: OverlayMode::Xsoverlay,
            ..Config::default()
        };
        config::save_setup_at(&path, &config).unwrap();
        let mut runtime = Runtime::at(path.clone(), true, None).unwrap();
        runtime.preview = false;
        runtime.offline_receive = true;
        runtime
            .executor
            .block_on(async { runtime.inner.lock().await.cfg = config });
        runtime.execute("connect", Patch::default()).unwrap();
        // Offline receivers spawn no Discord task. This stand-in is dropped, closing
        // the channel, exactly when the receivers are stopped.
        let (held, mut session) = oneshot::channel::<()>();
        let overlay = runtime.executor.block_on(async {
            let mut inner = runtime.inner.lock().await;
            let services = inner.services.as_mut().unwrap();
            services.tasks.push(tokio::spawn(async move {
                let _held = held;
                std::future::pending::<()>().await;
            }));
            services.fake_overlay_instance.clone()
        });
        runtime.discord.store(2, Ordering::SeqCst);
        runtime.control.set_bot_status(BotStatus::Online);

        let switch = |mode, source| Patch {
            overlay_mode: Some(mode),
            edit_source: Some(source),
            ..Patch::default()
        };
        for (mode, source) in [
            (OverlayMode::Native, EditSource::Vr),
            (OverlayMode::Auto, EditSource::Desktop),
            (OverlayMode::Disabled, EditSource::Vr),
            (OverlayMode::Xsoverlay, EditSource::Desktop),
            (OverlayMode::Native, EditSource::Desktop),
        ] {
            let view = runtime.execute("save", switch(mode, source)).unwrap();
            assert!(view.running);
            assert_eq!(view.overlay_mode, mode);
            assert_eq!(view.discord, 2, "{mode:?} dropped the Discord session");
            assert!(matches!(view.bot_status, BotStatus::Online));
            assert_eq!(config::setup_defaults(&path).unwrap().overlay_mode, mode);
            assert_eq!(session.try_recv(), Err(TryRecvError::Empty));
        }

        // A failed route switch keeps receiving too.
        runtime.fail_save.store(true, Ordering::SeqCst);
        assert!(
            runtime
                .execute("save", switch(OverlayMode::Auto, EditSource::Vr))
                .is_err()
        );
        runtime.fail_save.store(false, Ordering::SeqCst);
        assert!(runtime.view().running);
        assert_eq!(runtime.view().overlay_mode, OverlayMode::Native);
        assert_eq!(session.try_recv(), Err(TryRecvError::Empty));

        // A setting the receivers read replaces them, but not the overlay.
        let view = runtime
            .execute(
                "save",
                Patch {
                    overlay_mode: Some(OverlayMode::Auto),
                    volume: Some(55.0),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert!(view.running);
        assert_eq!(session.try_recv(), Err(TryRecvError::Closed));
        runtime.executor.block_on(async {
            let inner = runtime.inner.lock().await;
            let services = inner.services.as_ref().unwrap();
            assert!(Arc::ptr_eq(&overlay, &services.fake_overlay_instance));
            assert_eq!(services.overlay_mode, OverlayMode::Auto);
            assert_eq!(services.fake_notifier_config.notification_volume, 0.55);
        });
        runtime.execute("pause", Patch::default()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_reports_a_missing_config_directory() {
        let runtime = Runtime::at(PathBuf::new(), true, None).unwrap();
        assert_eq!(
            runtime.execute("save", Patch::default()).err().as_deref(),
            Some("設定の保存先を確認できません。")
        );
    }

    #[test]
    fn migration_failure_is_reported_as_a_startup_error() {
        let normal = Runtime::preview_for_test();
        assert!(!normal.view().error);
        let message = "旧設定を移行できませんでした。";
        let runtime =
            Runtime::at(normal.path.as_ref().clone(), true, Some(message.into())).unwrap();
        let view = runtime.view();
        assert!(view.error);
        assert_eq!(view.message, message);
    }

    #[test]
    fn blocked_autostart_preserves_the_startup_error() {
        let mut runtime = Runtime::preview_for_test();
        runtime.preview = false;
        let message = "設定を復号・読み込みできませんでした。";
        runtime.executor.block_on(async {
            let mut inner = runtime.inner.lock().await;
            inner.blocked = true;
            inner.error = true;
            inner.message = message.into();
        });
        runtime.autostart();
        let view = runtime.view();
        assert!(view.error && !view.running);
        assert_eq!(view.message, message);
    }

    #[test]
    fn finishing_onboarding_returns_the_current_connection_state() {
        let runtime = Runtime::preview_for_test();
        runtime.executor.block_on(async {
            runtime.inner.lock().await.cfg.onboarding_completed = Some(false);
        });
        assert!(runtime.view().onboarding);
        runtime.discord.store(0, Ordering::SeqCst);

        let view = runtime.execute("onboarding", Patch::default()).unwrap();
        assert!(!view.onboarding);
        assert_eq!(view.discord, 0);
        assert!(!view.running && !view.overlay);
        assert!(view == runtime.view());
    }

    #[test]
    fn a_launch_mode_option_on_a_first_run_is_not_shown_as_a_settings_error() {
        let r = Runtime::preview_for_test();
        // 設定が未入力（初回案内が必要）の状態。
        r.executor
            .block_on(async { r.inner.lock().await.cfg = Config::default() });
        let before = r.view();
        r.apply_launch_mode(true);
        let after = r.view();
        assert!(!after.error && after.message == before.message);
        // 起動時の理由（読み込み失敗・移行失敗）は、起動オプションの失敗で上書きしない。
        for blocked in [true, false] {
            r.executor.block_on(async {
                let mut inner = r.inner.lock().await;
                inner.blocked = blocked;
                inner.migration_failed = !blocked;
                inner.message = "起動時の理由".into();
                inner.error = true;
            });
            r.apply_launch_mode(true);
            let view = r.view();
            assert!(view.error && view.message == "起動時の理由");
        }
    }
    #[test]
    fn a_failed_reconnect_after_saving_is_a_warning_not_a_failed_save() {
        let done = saved_reply_with_conflict("保存しました。", None, Ok(()));
        assert!(!done.warning && done.message == "保存しました。");
        let failed = saved_reply_with_conflict(
            "保存しました。",
            None,
            Err("別のプロセスが接続中です。".into()),
        );
        assert!(failed.warning);
        assert!(failed.message.contains("設定は保存しました"));
        assert!(failed.message.contains("別のプロセスが接続中です。"));
    }
    #[test]
    fn pausing_for_an_update_reports_the_state_and_keeps_the_screen_message() {
        let r = Runtime::preview_for_test();
        let message = r.view().message.clone();
        // 受信していない（またはプレビュー）ときは「止めるものが無い」として成功する。
        assert!(!r.pause_for_update().was_running);
        assert_eq!(r.view().message, message);
        // 設定を読めない状態でも更新を妨げない（従来は pause が失敗し続け、更新が永久に待機した）。
        r.executor
            .block_on(async { r.inner.lock().await.blocked = true });
        assert!(!r.pause_for_update().was_running);
        assert_eq!(r.view().message, message);
        // 受信が動いていなかったので、再開は不要。再開の呼び出しは、読めない設定では失敗を返す。
        assert!(r.resume_for_update().is_err());
    }
    #[test]
    fn public_view_and_simulation_do_not_expose_credentials_or_count_as_live() {
        let r = Runtime::at(
            std::env::temp_dir().join("ditovr-preview-no-writes/config.json"),
            true,
            None,
        )
        .unwrap();
        r.executor.block_on(async {
            let mut i = r.inner.lock().await;
            i.cfg.client_secret = "secret-marker".into();
            i.cfg.access_token = "access-marker".into();
            i.cfg.refresh_token = "refresh-marker".into();
            i.cfg.bot_token = "bot-marker".into();
        });
        let serialized = serde_json::to_string(&r.view()).unwrap();
        for marker in [
            "secret-marker",
            "access-marker",
            "refresh-marker",
            "bot-marker",
        ] {
            assert!(!serialized.contains(marker));
        }
        assert!(r.execute("connect", Patch::default()).is_err());
        let v = r.execute("diagnose", Patch::default()).unwrap();
        assert_eq!(v.received, 0);
        assert_eq!(v.sent, 0);
        assert!(v.tests > 0);
    }
    #[test]
    fn saving_preserves_tokens_encrypts_secrets_and_rejects_invalid_changes() {
        let dir = std::env::temp_dir().join(format!("ditovr-runtime-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let r = Runtime::at(path.clone(), false, None).unwrap();
        let initial = r.view();
        assert!(initial.onboarding && !initial.error);
        let c = Config {
            client_id: "123".into(),
            client_secret: "fixture-secret".into(),
            notification_volume: 0.6,
            notification_sound: "default".into(),
            ..Config::default()
        };
        config::save_setup_at(&path, &c).unwrap();
        config::save_tokens("fixture-access", "fixture-refresh").unwrap();
        let view = r
            .execute(
                "save",
                Patch {
                    volume: Some(42.),
                    secret: Some(String::new()),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert_eq!(view.message, "設定を保存しました。");
        let saved = config::setup_defaults(&path).unwrap();
        assert_eq!(saved.notification_volume, 0.42);
        assert_eq!(saved.access_token, "fixture-access");
        assert_eq!(saved.refresh_token, "fixture-refresh");
        let bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("fixture-secret"));
        assert!(!text.contains("fixture-access"));
        assert!(
            r.execute(
                "save",
                Patch {
                    volume: Some(-1.),
                    ..Patch::default()
                }
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        drop(r);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn recovery_is_wired_live_and_keeps_pause_across_reconnect_and_update() {
        struct TestDirectory(PathBuf);
        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "ditovr-recovery-test-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let dir = TestDirectory(dir);
        let path = dir.0.join("config.json");
        let config = Config {
            client_id: "123".into(),
            client_secret: "fixture-secret".into(),
            ..Config::default()
        };
        config::save_setup_at(&path, &config).unwrap();
        // Avoid claiming the global OAuth save path used by the credential test.
        let mut r = Runtime::at(path.clone(), true, None).unwrap();
        r.preview = false;
        r.offline_receive = true;
        r.executor.block_on(async {
            r.inner.lock().await.cfg = config;
        });
        assert!(r.execute("connect", Patch::default()).unwrap().running);
        r.executor.block_on(async {
            assert!(
                r.inner
                    .lock()
                    .await
                    .services
                    .as_ref()
                    .unwrap()
                    .recovery
                    .is_none()
            );
        });
        r.control.set_bot_status(BotStatus::Online);
        let view = r
            .execute(
                "save",
                Patch {
                    xsoverlay_recovery: Some(true),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert!(view.running && view.recovery_policy.enabled);
        assert!(matches!(view.bot_status, BotStatus::Online));
        let old_status = r.executor.block_on(async {
            r.inner
                .lock()
                .await
                .services
                .as_ref()
                .unwrap()
                .recovery
                .as_ref()
                .unwrap()
                .status
                .clone()
        });
        let placement_saved = r
            .execute(
                "save",
                Patch {
                    overlay_width_m: Some(0.7),
                    overlay_x: Some(0.2),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert!(placement_saved.running);
        assert!(
            !old_status.has_changed().is_err(),
            "placement save replaced Services"
        );
        assert!(r.execute("pause_recovery", Patch::default()).is_ok());
        let after_save = r
            .execute(
                "save",
                Patch {
                    volume: Some(43.),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert!(after_save.running);
        assert_eq!(after_save.recovery_status.state, RecoveryState::Paused);
        assert!(!old_status.has_changed().is_err());
        assert!(r.pause_for_update().was_running);
        assert_eq!(r.view().recovery_status.state, RecoveryState::Paused);
        assert!(r.resume_for_update().is_ok());
        assert_eq!(r.view().recovery_status.state, RecoveryState::Paused);
        assert!(matches!(
            r.execute("restart_xsoverlay", Patch::default()),
            Err(error) if error.contains("一時停止中")
        ));
        let stopped = r.execute("pause", Patch::default()).unwrap();
        assert!(!stopped.running);
        assert_eq!(stopped.recovery_status.state, RecoveryState::Paused);
        let connected = r.execute("connect", Patch::default()).unwrap();
        assert_eq!(connected.recovery_status.state, RecoveryState::Paused);
        for enabled in [false, true] {
            let saved = r
                .execute(
                    "save",
                    Patch {
                        xsoverlay_recovery: Some(enabled),
                        ..Patch::default()
                    },
                )
                .unwrap();
            assert!(saved.running);
            if enabled {
                assert!(!matches!(
                    saved.recovery_status.state,
                    RecoveryState::Paused | RecoveryState::Disabled
                ));
            } else {
                assert_eq!(saved.recovery_status.state, RecoveryState::Disabled);
            }
        }
        r.executor.block_on(async {
            let mut status = r
                .inner
                .lock()
                .await
                .services
                .as_ref()
                .unwrap()
                .recovery
                .as_ref()
                .unwrap()
                .status
                .clone();
            tokio::time::timeout(
                Duration::from_secs(2),
                status.wait_for(|s| {
                    !matches!(s.state, RecoveryState::Paused | RecoveryState::Disabled)
                }),
            )
            .await
            .unwrap()
            .unwrap();
        });

        let old_status = r.executor.block_on(async {
            let inner = r.inner.lock().await;
            inner
                .services
                .as_ref()
                .unwrap()
                .recovery
                .as_ref()
                .unwrap()
                .status
                .clone()
        });
        for mode in [
            OverlayMode::Disabled,
            OverlayMode::Native,
            OverlayMode::Xsoverlay,
        ] {
            let saved = r
                .execute(
                    "save",
                    Patch {
                        overlay_mode: Some(mode),
                        ..Patch::default()
                    },
                )
                .unwrap();
            assert!(saved.running);
            assert_eq!(saved.overlay_mode, mode);
            assert!(old_status.has_changed().is_err());
            r.executor.block_on(async {
                let inner = r.inner.lock().await;
                assert_eq!(
                    inner.services.as_ref().unwrap().recovery.is_some(),
                    mode == OverlayMode::Xsoverlay
                );
            });
            if mode != OverlayMode::Xsoverlay {
                assert_eq!(saved.recovery_status.state, RecoveryState::Disabled);
                assert!(r.execute("restart_xsoverlay", Patch::default()).is_err());
            }
        }
        assert!(r.pause_for_update().was_running);

        r.debug = true;
        assert!(r.resume_for_update().is_ok());
        assert!(r.view().recovery_policy.enabled);
        assert_eq!(r.view().recovery_status.state, RecoveryState::Disabled);
        r.executor.block_on(async {
            assert!(
                r.inner
                    .lock()
                    .await
                    .services
                    .as_ref()
                    .unwrap()
                    .recovery
                    .is_none()
            );
        });
        for action in ["pause_recovery", "resume_recovery", "restart_xsoverlay"] {
            assert!(r.execute(action, Patch::default()).is_err());
        }
        r.executor.block_on(async {
            let locked = r.inner.lock().await;
            let mut shutdown = r.start_shutdown();
            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut shutdown)
                    .await
                    .is_err()
            );
            drop(locked);
            tokio::time::timeout(Duration::from_secs(2), shutdown)
                .await
                .unwrap()
                .unwrap();
        });
        assert!(!r.view().running);
        assert!(r.resume_for_update().is_err());
    }
    #[test]
    fn invalid_modes_and_duplicate_allowlist_use_core_validation() {
        let mut c = Config {
            client_id: "123".into(),
            client_secret: "test-only".into(),
            ..Config::default()
        };
        apply_patch(
            &mut c,
            Patch {
                sound_only: Some(true),
                ..Patch::default()
            },
        );
        assert!(c.validate().is_err());
        c.notification_sound_only = false;
        apply_patch(
            &mut c,
            Patch {
                allowlist: Some("123, 123".into()),
                ..Patch::default()
            },
        );
        assert!(c.validate().is_err());
    }

    #[test]
    fn vr_settings_page_commands_route_through_runtime_execute_and_preserve_non_vr_config() {
        use ditovr_core::vr::settings_page::{
            SettingId, SettingsPage, StepDirection, activate_setting, dispatch_command,
            set_numeric_setting, step_setting,
        };

        struct TestDirectory(PathBuf);
        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "ditovr-vr-settings-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let dir = TestDirectory(dir);
        let path = dir.0.join("config.json");
        let initial = Config {
            client_id: "123".into(),
            client_secret: "vr-settings-secret".into(),
            notification_sound: "default".into(),
            notification_volume: 0.6,
            ..Config::default()
        };
        config::save_setup_at(&path, &initial).unwrap();

        let mut runtime = Runtime::at(path.clone(), true, None).unwrap();
        runtime.preview = false;
        runtime.executor.block_on(async {
            runtime.inner.lock().await.cfg = initial.clone();
        });

        let view = runtime.view();
        let mut page = SettingsPage::new(SettingsValues::from(&view), view.recovery_status);

        // Apply VR setting changes through the page model -> SettingsHost -> Runtime::execute.
        // Default overlay_mode is Xsoverlay; activating OverlayMode steps Xsoverlay -> Auto -> Native.
        let change = activate_setting(&page, SettingId::OverlayMode).unwrap();
        let view = dispatch_command(&runtime, change.command.unwrap()).unwrap();
        assert_eq!(view.overlay_mode, OverlayMode::Auto);
        page = change
            .page
            .with_snapshot(SettingsValues::from(&view), view.recovery_status);

        let change = activate_setting(&page, SettingId::OverlayMode).unwrap();
        let view = dispatch_command(&runtime, change.command.unwrap()).unwrap();
        assert_eq!(view.overlay_mode, OverlayMode::Native);
        page = change
            .page
            .with_snapshot(SettingsValues::from(&view), view.recovery_status);

        let change =
            step_setting(&page, SettingId::OverlayAnchor, StepDirection::Increase).unwrap();
        let view = dispatch_command(&runtime, change.command.unwrap()).unwrap();
        assert_eq!(view.overlay_anchor, OverlayAnchor::Left);
        page = change
            .page
            .with_snapshot(SettingsValues::from(&view), view.recovery_status);

        let change = set_numeric_setting(&page, SettingId::OverlayX, 0.5).unwrap();
        let view = dispatch_command(&runtime, change.command.unwrap()).unwrap();
        assert_eq!(view.overlay_x, 0.5);
        page = change
            .page
            .with_snapshot(SettingsValues::from(&view), view.recovery_status);

        let change = step_setting(
            &page,
            SettingId::NotificationTimeout,
            StepDirection::Increase,
        )
        .unwrap();
        let view = dispatch_command(&runtime, change.command.unwrap()).unwrap();
        assert_eq!(view.timeout, 6.0);
        page = change
            .page
            .with_snapshot(SettingsValues::from(&view), view.recovery_status);

        // Persisted on disk via the single existing save path, keeping non-VR settings intact.
        let saved = config::setup_defaults(&path).unwrap();
        assert_eq!(saved.overlay_mode, OverlayMode::Native);
        assert_eq!(saved.overlay_anchor, OverlayAnchor::Left);
        assert_eq!(saved.overlay_x, 0.5);
        assert_eq!(saved.notification_timeout, 6.0);
        assert_eq!(saved.notification_sound, "default");
        assert_eq!(saved.notification_volume, 0.6);
        assert_eq!(saved.client_secret, "vr-settings-secret");

        // Out-of-range direct patch is also rejected by Runtime::execute("save") without writing.
        let before_invalid = std::fs::read(&path).unwrap();
        assert!(
            dispatch_command(
                &runtime,
                SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_x: Some(2.5),
                    ..SettingsPatch::default()
                }),
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before_invalid);

        // Reset VR settings while preserving the overlay mode and non-VR settings.
        let reset = activate_setting(&page, SettingId::ResetDefaults).unwrap();
        let view = dispatch_command(&runtime, reset.command.unwrap()).unwrap();
        let mut expected_defaults = SettingsValues::defaults();
        expected_defaults.overlay_mode = OverlayMode::Native;
        expected_defaults.notification_sound_configured = true;
        assert_eq!(SettingsValues::from(&view), expected_defaults);
        let restored = config::setup_defaults(&path).unwrap();
        assert_eq!(restored.overlay_mode, OverlayMode::Native);
        assert_eq!(restored.overlay_anchor, OverlayAnchor::Hmd);
        assert_eq!(restored.overlay_x, 0.0);
        assert_eq!(restored.notification_timeout, 5.0);
        assert_eq!(restored.notification_sound, "default");
        assert_eq!(restored.client_secret, "vr-settings-secret");

        // Runtime action commands route through existing Runtime::execute guards.
        for command in [
            SettingsCommand::PauseRecovery,
            SettingsCommand::ResumeRecovery,
            SettingsCommand::RestartXsOverlay,
            SettingsCommand::TestNotification,
        ] {
            assert!(dispatch_command(&runtime, command).is_err());
        }

        // Removed SteamVR startup registration actions are rejected without invoking OpenVR.
        let preview = Runtime::preview_for_test();
        for action in [
            "steamvr_startup_status",
            "register_steamvr_startup",
            "unregister_steamvr_startup",
        ] {
            assert!(preview.execute(action, Patch::default()).is_err());
        }
    }

    #[test]
    fn cross_path_conflicts_warn_preserve_untouched_fields_and_sync_update_gate() {
        use ditovr_core::vr::settings_page::{
            SettingId, SettingsPage, dispatch_command, dispatch_page_command, set_numeric_setting,
        };

        struct TestDirectory(PathBuf);
        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "ditovr-conflict-test-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let dir = TestDirectory(dir);
        let path = dir.0.join("config.json");
        let initial = Config {
            client_id: "123".into(),
            client_secret: "conflict-secret".into(),
            notification_sound: "default".into(),
            notification_volume: 0.6,
            notification_timeout: 5.0,
            ..Config::default()
        };
        config::save_setup_at(&path, &initial).unwrap();

        let mut runtime = Runtime::at(path.clone(), true, None).unwrap();
        runtime.preview = false;
        runtime.executor.block_on(async {
            runtime.inner.lock().await.cfg = initial.clone();
        });

        let gate = Arc::new(crate::update::UpdateGate::default());
        runtime.attach_update_gate(gate.clone());

        let initial_view = runtime.view();
        let desktop_base = SettingsValues::from(&initial_view);
        let page = SettingsPage::new(
            SettingsValues::from(&initial_view),
            initial_view.recovery_status,
        );

        // 1. Desktop has an unsaved edit on timeout = 12.0; VR edits timeout = 8.0.
        runtime.publish_desktop_draft(Some(SettingsPatch {
            notification_timeout: Some(12.0),
            ..SettingsPatch::default()
        }));
        let vr_edit = set_numeric_setting(&page, SettingId::NotificationTimeout, 8.0).unwrap();
        runtime.publish_vr_draft(vr_edit.page.unsaved_patch_if_dirty());
        assert!(
            !gate.try_reserve(),
            "unsaved VR draft blocks auto-update via UpdateGate"
        );

        // VR saves through the single Runtime::execute("save") path -> succeeds with conflict warning.
        let vr_saved =
            dispatch_page_command(&runtime, &vr_edit.page, vr_edit.command.unwrap()).unwrap();
        assert_eq!(vr_saved.timeout, 8.0);
        assert!(vr_saved.error);
        assert!(
            vr_saved
                .conflict_warning
                .as_deref()
                .is_some_and(|w| w.contains("デスクトップ側") && w.contains("表示時間"))
        );
        assert_eq!(vr_saved.settings_revision, 1);
        assert!(
            gate.try_reserve(),
            "saving VR draft clears VR editing on UpdateGate"
        );
        gate.release();

        // VR also saves overlay_x = 0.5 (without conflict on Desktop).
        let page = vr_edit.page.with_saved_snapshot(
            vr_saved.settings_revision,
            SettingsValues::from(&vr_saved),
            vr_saved.recovery_status,
            vr_saved.conflict_warning.clone(),
        );
        let vr_x = set_numeric_setting(&page, SettingId::OverlayX, 0.5).unwrap();
        let vr_x_saved =
            dispatch_page_command(&runtime, &vr_x.page, vr_x.command.unwrap()).unwrap();
        assert_eq!(vr_x_saved.overlay_x, 0.5);
        assert!(!vr_x_saved.error);
        assert!(vr_x_saved.conflict_warning.is_none());

        // 2. Desktop saves its stale-base draft: edited timeout = 12.0, untouched overlay_x = 0.0.
        //    VR's untouched overlay_x = 0.5 is preserved; conflicting timeout = 12.0 is saved with warning.
        let desktop_saved = runtime
            .execute(
                "save",
                Patch {
                    timeout: Some(12.0),
                    overlay_x: Some(0.0),
                    edit_source: Some(EditSource::Desktop),
                    base_values: Some(desktop_base),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert_eq!(desktop_saved.timeout, 12.0);
        assert_eq!(desktop_saved.overlay_x, 0.5);
        assert!(desktop_saved.error);
        assert!(
            desktop_saved
                .conflict_warning
                .as_deref()
                .is_some_and(|w| w.contains("VR 側") && w.contains("表示時間"))
        );
        let on_disk = config::setup_defaults(&path).unwrap();
        assert_eq!(on_disk.notification_timeout, 12.0);
        assert_eq!(on_disk.overlay_x, 0.5);

        // 3. An unavailable preview returns an explanation for the VR dashboard.
        let err = dispatch_command(&runtime, SettingsCommand::PreviewOverlay)
            .err()
            .unwrap();
        assert!(err.contains("表示方式"));
        runtime.executor.block_on(async {
            runtime.inner.lock().await.conflict_warning = Some("old warning".into());
        });
        assert!(runtime.execute("unknown", Patch::default()).is_err());
        assert!(runtime.view().conflict_warning.is_none());

        runtime
            .execute(
                "save",
                Patch {
                    overlay_mode: Some(OverlayMode::Disabled),
                    ..Patch::default()
                },
            )
            .unwrap();
        let err = dispatch_command(&runtime, SettingsCommand::PreviewOverlay)
            .err()
            .unwrap();
        assert!(err.contains("表示方式"));

        runtime
            .execute(
                "save",
                Patch {
                    overlay_mode: Some(OverlayMode::Native),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert!(dispatch_command(&runtime, SettingsCommand::PreviewOverlay).is_err());
        runtime.executor.block_on(async {
            runtime.inner.lock().await.cfg.notification_sound_only = true;
        });
        let err = dispatch_command(&runtime, SettingsCommand::PreviewOverlay)
            .err()
            .unwrap();
        assert!(err.contains("通知音のみ"));
    }

    #[test]
    fn debug_mode_rejects_overlay_test_and_allows_diagnose() {
        struct TestDirectory(PathBuf);
        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "ditovr-debug-test-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let dir = TestDirectory(dir);
        let path = dir.0.join("config.json");
        let config = Config {
            client_id: "123".into(),
            client_secret: "debug-secret".into(),
            notification_sound: "default".into(),
            notification_volume: 0.6,
            ..Config::default()
        };
        config::save_setup_at(&path, &config).unwrap();

        let mut runtime = Runtime::at(path, true, None).unwrap();
        runtime.preview = false;
        runtime.debug = true;
        runtime.offline_receive = true;
        runtime.executor.block_on(async {
            runtime.inner.lock().await.cfg = config;
        });

        let connected = runtime.execute("connect", Patch::default()).unwrap();
        assert!(connected.running);
        assert_eq!(
            connected.overlay_status,
            OverlayStatus::inactive(OverlayReason::DiagnosticOnly)
        );
        assert!(!connected.overlay);

        assert_eq!(
            runtime.execute("test", Patch::default()).err().as_deref(),
            Some("通知オーバーレイに接続してから試してください。")
        );
        assert_eq!(runtime.view().tests, 0);

        let diagnosed = runtime.execute("diagnose", Patch::default()).unwrap();
        assert!(diagnosed.tests > 0);
        assert_eq!(diagnosed.received, 0);
        assert_eq!(diagnosed.sent, 0);

        let stopped = runtime.execute("pause", Patch::default()).unwrap();
        assert!(!stopped.running);
    }

    #[test]
    fn vr_dashboard_command_task_saves_via_settings_host_and_publishes_updated_view() {
        struct TestDirectory(PathBuf);
        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "ditovr-vr-cmd-task-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let dir = TestDirectory(dir);
        let path = dir.0.join("config.json");
        let initial = Config {
            client_id: "123".into(),
            client_secret: "vr-task-secret".into(),
            notification_sound: "default".into(),
            notification_volume: 0.6,
            ..Config::default()
        };
        config::save_setup_at(&path, &initial).unwrap();

        let mut runtime = Runtime::at(path.clone(), true, None).unwrap();
        runtime.preview = false;
        runtime.executor.block_on(async {
            runtime.inner.lock().await.cfg = initial.clone();
        });

        let gate = Arc::new(crate::update::UpdateGate::default());
        runtime.attach_update_gate(gate.clone());

        let view = runtime.view();
        let initial_page = SettingsPage::new(SettingsValues::from(&view), view.recovery_status);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (view_tx, mut view_rx) = mpsc::unbounded_channel();
        let task = runtime.executor.spawn(run_vr_settings_commands(
            runtime.clone(),
            initial_page,
            cmd_rx,
            view_tx,
            Arc::new(AtomicBool::new(true)),
        ));

        // Conflict detection runs through dispatch_page_command when Desktop has an unsaved draft.
        runtime.publish_desktop_draft(Some(SettingsPatch {
            notification_timeout: Some(12.0),
            ..SettingsPatch::default()
        }));
        cmd_tx
            .send(SettingsCommand::SaveSettings(SettingsPatch {
                overlay_x: Some(0.35),
                notification_timeout: Some(9.0),
                ..SettingsPatch::default()
            }))
            .unwrap();
        let updated = runtime
            .executor
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), view_rx.recv()).await })
            .unwrap()
            .unwrap();
        assert_eq!(updated.values.overlay_x, 0.35);
        assert_eq!(updated.values.notification_timeout, 9.0);
        assert!(updated.command_response);
        assert!(
            updated
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("デスクトップ側"))
        );
        assert!(
            runtime
                .view()
                .conflict_warning
                .as_deref()
                .is_some_and(|w| w.contains("デスクトップ側") && w.contains("表示時間"))
        );
        runtime.publish_desktop_draft(None);
        let on_disk = config::setup_defaults(&path).unwrap();
        assert_eq!(on_disk.overlay_x, 0.35);
        assert_eq!(on_disk.notification_timeout, 9.0);
        assert_eq!(on_disk.client_secret, "vr-task-secret");
        assert_eq!(on_disk.notification_sound, "default");
        assert!(gate.try_reserve());
        gate.release();

        // Out-of-range save is rejected without overwriting disk and republishes saved values.
        let bytes_before = std::fs::read(&path).unwrap();
        cmd_tx
            .send(SettingsCommand::SaveSettings(SettingsPatch {
                overlay_x: Some(9.9),
                ..SettingsPatch::default()
            }))
            .unwrap();
        let reverted = runtime
            .executor
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), view_rx.recv()).await })
            .unwrap()
            .unwrap();
        assert_eq!(reverted.values.overlay_x, 0.35);
        assert!(reverted.command_response);
        assert!(reverted.error.is_some());
        assert_eq!(std::fs::read(&path).unwrap(), bytes_before);
        assert!(gate.try_reserve());
        gate.release();

        cmd_tx.send(SettingsCommand::TestNotification).unwrap();
        let failed_test = runtime
            .executor
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), view_rx.recv()).await })
            .unwrap()
            .unwrap();
        assert!(failed_test.command_response);
        assert!(
            failed_test
                .error
                .as_deref()
                .is_some_and(|error| error.contains("接続"))
        );

        drop(cmd_tx);
        runtime
            .executor
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), task).await })
            .unwrap()
            .unwrap();
    }

    /// Regression: after a notification pinned the cached sound, saving settings
    /// must replace the file in the same directory and keep receiving.
    #[test]
    fn saving_with_a_pinned_notification_sound_keeps_receiving() {
        // Pins last for the process lifetime, so these fixtures stay in the OS temp.
        let directory = std::env::temp_dir().join(format!(
            "ditovr-pinned-save-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        let settings = directory.join("DiToVR");
        std::fs::create_dir_all(&settings).unwrap();
        let path = settings.join("config.json");
        let source = directory.join("source.mp3");
        std::fs::write(
            &source,
            include_bytes!("../../tests/fixtures/audio/sine-1ch.mp3"),
        )
        .unwrap();
        let config = Config {
            client_id: "123".into(),
            client_secret: "fixture-secret".into(),
            notification_sound: source.to_str().unwrap().into(),
            ..Config::default()
        };
        config::save_setup_at(&path, &config).unwrap();
        let mut runtime = Runtime::at(path.clone(), true, None).unwrap();
        runtime.preview = false;
        runtime.offline_receive = true;
        runtime
            .executor
            .block_on(async { runtime.inner.lock().await.cfg = config });
        runtime.execute("connect", Patch::default()).unwrap();
        let prepared = runtime.executor.block_on(async {
            let inner = runtime.inner.lock().await;
            let services = inner.services.as_ref().unwrap();
            services.fake_notifier_config.notification_sound.clone()
        });
        assert!(std::path::Path::new(&prepared).starts_with(settings.join("sound-cache")));
        ditovr_core::vr::notification_audio_path(&prepared).unwrap();

        // A change that reconnects the receivers, then one applied live.
        let view = runtime
            .execute(
                "save",
                Patch {
                    volume: Some(55.0),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert!(view.running);
        let view = runtime
            .execute(
                "save",
                Patch {
                    overlay_x: Some(0.25),
                    ..Patch::default()
                },
            )
            .unwrap();
        assert!(view.running);
        let saved = config::setup_defaults(&path).unwrap();
        assert_eq!(saved.notification_volume, 0.55);
        assert_eq!(saved.overlay_x, 0.25);
        runtime.execute("pause", Patch::default()).unwrap();
    }

    #[test]
    fn stage_s2_notification_timeout_change_is_live() {
        let original = Config::default();
        let mut changed = original.clone();
        changed.notification_timeout = 9.0;
        assert!(
            only_live_changed(&original, &changed),
            "Stage S2 makes notification_timeout live-updatable without receiver restart"
        );
    }
}

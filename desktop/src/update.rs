//! 通常版の署名付き自動更新。Store版では通信・保存・インストーラー起動を行わない。
//! 配布済みTauri版と同じフィード・署名(minisign)・バージョン結合を使い、互換性を保つ。
use base64::Engine;
use minisign_verify::{PublicKey, Signature};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
const REPOSITORY_PATH: &str = "/Yumiiiiiiiiii/DiToVR/releases/download/";
const LEGACY_REPOSITORY_PATH: &str = "/Yumiiiiiiiiii/discord_To_VR/releases/download/";
/// 既存の更新署名鍵(公開鍵のみ)。鍵や形式を変えると配布済みの版が更新できなくなる。
pub const PUBLIC_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDg5OERDNjFDNTZGOUFBRkQKUldUOXF2bFdITWFOaVVjWHBLdC9xNUFCclNoOEl4QVJaZkQxT3M1Y1k3b3Q3aEtqcVkvUXBscEkK";
pub const ENDPOINTS: [&str; 2] = [
    "https://raw.githubusercontent.com/Yumiiiiiiiiii/DiToVR/updates/latest.json",
    "https://github.com/Yumiiiiiiiiii/DiToVR/releases/latest/download/latest.json",
];
const PLATFORM: &str = "windows-x86_64";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Idle,
    Checking,
    Current,
    Available,
    Downloading,
    Waiting,
    Installing,
    Error,
}

#[derive(Clone)]
pub struct UpdateStatus {
    pub current_version: String,
    pub store_managed: bool,
    pub auto_update: bool,
    pub supported: bool,
    pub can_check: bool,
    pub disabled_reason: Option<String>,
    pub phase: Phase,
    pub version: Option<String>,
    pub notes: Option<String>,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub checked_at_ms: Option<u64>,
    pub message: Option<String>,
    /// 適用の段階（待機・適用中）で失敗した回数。画面が状態を取りこぼしても、未表示の失敗を一度だけ通知できる。
    pub apply_failures: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preferences {
    auto_update: bool,
}

#[derive(Deserialize)]
struct Feed {
    version: String,
    notes: Option<String>,
    platforms: std::collections::HashMap<String, Platform>,
}
#[derive(Deserialize)]
struct Platform {
    url: String,
    signature: String,
}

pub struct Release {
    pub version: String,
    pub notes: Option<String>,
    url: reqwest::Url,
    signature: String,
}

/// 更新の適用前に呼ぶ確認。未保存の編集中などは false を返し、適用を待つ。
pub trait Host: Send + Sync + 'static {
    /// 設定の編集と排他的に「適用中」を予約し、受信を止める。予約できない間は false。
    /// 予約は `cancel`（中止・失敗）までか、アプリの終了まで保持する。
    fn prepare(&self) -> Result<bool, &'static str>;
    /// インストーラーの起動直前の確定。編集が始まっていて予約が取り消されたときは false。
    fn commit(&self) -> bool {
        true
    }
    /// 予約を解放し、止めていた受信を更新前の状態に戻す。戻せたら（戻す必要が無い場合を含む）true。
    fn cancel(&self) -> bool;
    /// インストーラー起動成功後、プロセス終了前にアプリ側のリソースを解放する。
    fn cleanup_before_exit(&self) {}
}

#[derive(Default)]
struct GateState {
    phase: u8,
    desktop_editing: bool,
    vr_editing: bool,
}

/// 設定の編集と更新の適用を排他にする状態。画面（UIスレッド）、VR 側編集、更新タスクが共有する。
///
/// 空き → 編集中（画面または VR 側が公開）／予約済み（更新が予約）→ 確定要求 → 確定（インストーラー起動の直前）。
/// - 更新は編集中でなければ `try_reserve` で予約する。予約中に画面または VR 側が編集を公開すると、
///   予約を取り消し（編集中へ戻す）、更新は確定できずに待ち直す。ユーザーの編集が常に優先される。
/// - 確定は更新が `request_commit` で要求し、**入力を変更するのと同じUIスレッド**が、その時点の
///   最新の編集状態を見て `publish_editing` の中で決める。入力の変更と確定の判断が同じスレッドで
///   直列になるため、「入力したのに公開前に確定される」競合は起きない。
/// - 確定後は編集の公開で取り消せない。確定からプロセスの終了までは、インストーラーの起動だけで、
///   ごくわずかな時間である。
#[derive(Default)]
pub struct UpdateGate(Mutex<GateState>);

impl UpdateGate {
    const IDLE: u8 = 0;
    const EDITING: u8 = 1;
    const RESERVED: u8 = 2;
    const REQUESTED: u8 = 3;
    const COMMITTED: u8 = 4;

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 画面（UIスレッド）が、最新の編集状態（未保存の入力があるか）を渡して呼ぶ。
    /// 更新が確定済み（取り消せない）なら true を返す。
    pub fn publish_editing(&self, editing: bool) -> bool {
        let mut g = self.lock();
        if g.phase == Self::COMMITTED {
            return true;
        }
        g.desktop_editing = editing;
        let any_editing = g.desktop_editing || g.vr_editing;
        match (g.phase, any_editing) {
            // 確定の判断は、入力を変更する側（UIスレッド）が最新の状態で行う。
            (Self::REQUESTED, false) => {
                g.phase = Self::COMMITTED;
                true
            }
            (Self::IDLE | Self::RESERVED | Self::REQUESTED, true) => {
                g.phase = Self::EDITING;
                false
            }
            (Self::EDITING, false) => {
                g.phase = Self::IDLE;
                false
            }
            _ => false,
        }
    }

    /// VR 側の未保存編集状態を反映する。更新が確定済みなら true を返す。
    /// 確定（REQUESTED → COMMITTED）は常に UI スレッドの `publish_editing` に委ねる。
    pub fn set_vr_editing(&self, editing: bool) -> bool {
        let mut g = self.lock();
        if g.phase == Self::COMMITTED {
            return true;
        }
        g.vr_editing = editing;
        let any_editing = g.desktop_editing || g.vr_editing;
        match (g.phase, any_editing) {
            (Self::IDLE | Self::RESERVED | Self::REQUESTED, true) => {
                g.phase = Self::EDITING;
            }
            (Self::EDITING, false) => {
                g.phase = Self::IDLE;
            }
            _ => {}
        }
        false
    }

    /// Reserve before accepting a VR value or queuing a command. A committed
    /// update rejects input; a pending update is cancelled by the reservation.
    pub fn try_begin_vr_input(&self) -> bool {
        !self.set_vr_editing(true)
    }

    /// 編集中でなければ適用を予約する。
    pub fn try_reserve(&self) -> bool {
        let mut g = self.lock();
        if g.phase == Self::IDLE && !g.desktop_editing && !g.vr_editing {
            g.phase = Self::RESERVED;
            true
        } else {
            false
        }
    }

    pub fn is_committed(&self) -> bool {
        self.lock().phase == Self::COMMITTED
    }
    /// 確定を要求する。画面が確定するか、編集を優先して取り消すまで待つ（更新側のスレッドで呼ぶ）。
    /// 確定できたら true。編集が始まった・時間内に画面が応答しなかったときは false。
    pub fn commit(&self, timeout: Duration) -> bool {
        if !self.request_commit() {
            return false;
        }
        self.wait_for_commit(timeout)
    }

    fn request_commit(&self) -> bool {
        let mut g = self.lock();
        if g.phase == Self::RESERVED && !g.desktop_editing && !g.vr_editing {
            g.phase = Self::REQUESTED;
            true
        } else {
            false
        }
    }

    fn wait_for_commit(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let mut g = self.lock();
            match g.phase {
                Self::COMMITTED => return true,
                Self::REQUESTED if std::time::Instant::now() < deadline => {
                    drop(g);
                    std::thread::sleep(Duration::from_millis(20));
                }
                // 画面が応答しない間は確定しない（予約に戻して待ち直す）。
                Self::REQUESTED => {
                    g.phase = Self::RESERVED;
                    return false;
                }
                _ => return false,
            }
        }
    }
    /// 中止・失敗のとき。編集中へ戻された状態は変えない。
    pub fn release(&self) {
        let mut g = self.lock();
        if matches!(g.phase, Self::RESERVED | Self::REQUESTED | Self::COMMITTED) {
            g.phase = if g.desktop_editing || g.vr_editing {
                Self::EDITING
            } else {
                Self::IDLE
            };
        }
    }
}

/// Host のコールバックは同期で Runtime::execute（block_on）に届くため、非同期タスク上で直接呼ぶと
/// 「ランタイム内でのランタイム起動」で panic する。専用のブロッキングスレッドで実行する。
async fn call_host<T: Send + 'static>(
    host: &Arc<dyn Host>,
    f: impl FnOnce(&dyn Host) -> T + Send + 'static,
) -> Option<T> {
    let host = host.clone();
    tokio::task::spawn_blocking(move || f(host.as_ref()))
        .await
        .ok()
}

/// 失敗・panic・キャンセルのどの経路でも busy を解除する。
struct BusyGuard(Arc<AtomicBool>);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub struct Updater {
    status: Arc<Mutex<UpdateStatus>>,
    busy: Arc<AtomicBool>,
    write: Arc<Mutex<()>>,
    path: Arc<PathBuf>,
    network_enabled: bool,
    executor: Arc<tokio::runtime::Runtime>,
}

/// パッケージidentityがあるMSIX実行も、feature無しのビルドでStore管理として扱う。
/// 想定外のWindows APIエラーでは更新を有効にしない。
pub fn store_managed() -> bool {
    use windows_sys::Win32::{
        Foundation::APPMODEL_ERROR_NO_PACKAGE, Storage::Packaging::Appx::GetCurrentPackageFullName,
    };
    let mut length = 0;
    cfg!(feature = "microsoft-store")
        || unsafe { GetCurrentPackageFullName(&mut length, std::ptr::null_mut()) }
            != APPMODEL_ERROR_NO_PACKAGE
}

impl Updater {
    pub fn new(path: PathBuf, preview: bool, debug: bool) -> Result<Self, String> {
        Self::with(path, preview, debug, store_managed())
    }
    fn with(
        path: PathBuf,
        preview: bool,
        debug: bool,
        store_managed: bool,
    ) -> Result<Self, String> {
        let network_enabled = !store_managed && !preview && !debug && !cfg!(debug_assertions);
        let (auto_update, problem) = if store_managed {
            (false, None)
        } else if preview {
            (true, None)
        } else {
            match std::fs::read(&path) {
                Ok(bytes) => match serde_json::from_slice::<Preferences>(&bytes) {
                    Ok(prefs) => (prefs.auto_update, None),
                    Err(_) => (false, Some("更新設定を読めませんでした。自動更新を切り替えて設定を保存し直してください。".into())),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (true, None),
                Err(_) => (false, Some("更新設定を読めませんでした。保存先を確認してください。".into())),
            }
        };
        let supported = network_enabled && installed_executable();
        let disabled_reason = if store_managed {
            Some("このアプリの更新は Microsoft Store が管理します。Microsoft Store の「ライブラリ」で更新を確認できます。".into())
        } else if preview {
            Some("画面プレビューでは更新の通信・適用を行いません。".into())
        } else if debug {
            Some("-debug では Discord の受信テストだけを行います。更新は通常起動で確認してください。".into())
        } else if cfg!(debug_assertions) {
            Some("開発ビルドでは更新を適用しません。配布版を使用してください。".into())
        } else if !supported {
            Some(
                "自動適用にはインストーラー版が必要です。ZIP 版では更新の確認だけを行います。"
                    .into(),
            )
        } else {
            None
        };
        let executor = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|_| "更新処理を開始できません。")?;
        Ok(Self {
            status: Arc::new(Mutex::new(UpdateStatus {
                current_version: env!("CARGO_PKG_VERSION").into(),
                store_managed,
                auto_update,
                supported,
                can_check: network_enabled,
                disabled_reason,
                phase: Phase::Idle,
                version: None,
                notes: None,
                downloaded: 0,
                total: None,
                checked_at_ms: None,
                message: problem,
                apply_failures: 0,
            })),
            busy: Arc::new(AtomicBool::new(false)),
            write: Arc::new(Mutex::new(())),
            path: Arc::new(path),
            network_enabled,
            executor: Arc::new(executor),
        })
    }
    fn mutate(&self, action: impl FnOnce(&mut UpdateStatus)) {
        action(&mut self.status.lock().unwrap_or_else(|e| e.into_inner()));
    }
    pub fn snapshot(&self) -> UpdateStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub fn report_migration_failure(&self) {
        if self.snapshot().store_managed {
            return;
        }
        self.mutate(|s| {
            s.auto_update = false;
            s.phase = Phase::Error;
            s.message = Some("以前の更新設定を移行できなかったため、自動更新を停止しました。保存先を確認し、自動アップデートを切り替えて保存し直してください。".into());
        });
    }
    fn fail(&self, message: &str) {
        self.mutate(|s| {
            s.phase = Phase::Error;
            s.message = Some(message.into());
        });
    }
    /// 適用の段階での失敗。状態・文言・回数を一度に更新して返す（そのまま `Err` にできる）。
    fn apply_failed(&self, message: &str) -> String {
        self.mutate(|s| {
            s.phase = Phase::Error;
            s.message = Some(message.into());
            s.apply_failures += 1;
        });
        message.into()
    }
    pub fn set_auto_update(&self, enabled: bool) -> Result<(), String> {
        if self.snapshot().store_managed {
            return Err("更新の設定は Microsoft Store で変更してください。".into());
        }
        let _write = self.write.lock().unwrap_or_else(|e| e.into_inner());
        if self.snapshot().phase == Phase::Installing {
            return Err("更新の適用中は切り替えできません。".into());
        }
        if self.network_enabled {
            let bytes = serde_json::to_vec_pretty(&Preferences {
                auto_update: enabled,
            })
            .map_err(|_| "更新設定を保存できませんでした。".to_string())?;
            // 秘密情報を含まない1項目の設定。config.jsonには触れない。
            ditovr_core::config::write_generated_file(&self.path, &bytes).map_err(|_| {
                "更新設定を保存できませんでした。保存先を確認してください。".to_string()
            })?;
        }
        self.mutate(|s| s.auto_update = enabled);
        Ok(())
    }
    /// 手動確認。別の更新処理が進行中なら何もしない。
    pub fn check_now(&self, host: Arc<dyn Host>) {
        let this = self.clone();
        self.executor.spawn(async move {
            let _ = this.run_check(host).await;
        });
    }
    /// 起動15秒後から12時間おきに確認する。
    pub fn start(&self, host: Arc<dyn Host>) {
        if !self.network_enabled {
            return;
        }
        let this = self.clone();
        self.executor.spawn(async move {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let mut next = tokio::time::Instant::now();
            let mut before = false;
            loop {
                let enabled = this.snapshot().auto_update;
                if enabled && (!before || tokio::time::Instant::now() >= next) {
                    let _ = this.run_check(host.clone()).await;
                    next = tokio::time::Instant::now() + CHECK_INTERVAL;
                }
                before = enabled;
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
    }
    async fn run_check(&self, host: Arc<dyn Host>) -> Result<(), String> {
        if !self.network_enabled {
            return Err(self.snapshot().disabled_reason.unwrap_or_default());
        }
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err("更新処理が進行中です。".into());
        }
        let _busy = BusyGuard(self.busy.clone());
        let result = self.update_flow(host).await;
        if let Err(message) = &result {
            self.fail(message);
        }
        result
    }
    async fn update_flow(&self, host: Arc<dyn Host>) -> Result<(), String> {
        self.mutate(|s| {
            s.phase = Phase::Checking;
            s.message = None;
            s.version = None;
            s.notes = None;
            s.downloaded = 0;
            s.total = None;
        });
        let client = reqwest::Client::builder()
            .https_only(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| "更新の準備ができませんでした。")?;
        let result = fetch_release(&client, &ENDPOINTS, env!("CARGO_PKG_VERSION")).await;
        self.mutate(|s| {
            s.checked_at_ms = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
            )
        });
        let release = match result? {
            Some(release) => release,
            None => {
                self.mutate(|s| s.phase = Phase::Current);
                return Ok(());
            }
        };
        self.mutate(|s| {
            s.phase = Phase::Available;
            s.version = Some(release.version.clone());
            s.notes = release
                .notes
                .as_ref()
                .map(|n| n.chars().take(4000).collect());
        });
        let status = self.snapshot();
        if !status.auto_update || !status.supported {
            return Ok(());
        }
        self.mutate(|s| s.phase = Phase::Downloading);
        let bytes = download(&client, &release, |chunk, total| {
            self.mutate(|s| {
                s.downloaded = s.downloaded.saturating_add(chunk);
                s.total = total;
            })
        })
        .await
        .map_err(|_| "更新ファイルのダウンロードまたは署名・バージョン検証に失敗しました。現在のアプリは変更していません。".to_string())?;
        // 検証済みのインストーラーは先に一時フォルダーへ書き出し、確定から起動までを最短にする。
        let staged = tokio::task::spawn_blocking(move || stage_installer(&bytes))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or("更新インストーラーを準備できませんでした。現在のアプリは変更していません。")?;
        self.mutate(|s| s.phase = Phase::Waiting);
        loop {
            loop {
                if !self.snapshot().auto_update {
                    self.mutate(|s| s.phase = Phase::Available);
                    return Ok(());
                }
                match call_host(&host, |h| h.prepare()).await {
                    Some(Ok(true)) => break,
                    Some(Err(message)) => {
                        let _ = call_host(&host, |h| h.cancel()).await;
                        return Err(self.apply_failed(message));
                    }
                    _ => {}
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let apply = {
                let _write = self.write.lock().unwrap_or_else(|e| e.into_inner());
                let enabled = self.snapshot().auto_update;
                self.mutate(|s| {
                    s.phase = if enabled {
                        Phase::Installing
                    } else {
                        Phase::Available
                    }
                });
                enabled
            };
            if !apply {
                if !call_host(&host, |h| h.cancel()).await.unwrap_or(false) {
                    return Err(self.apply_failed(RESUME_FAILED));
                }
                return Ok(());
            }
            if call_host(&host, |h| h.commit()).await.unwrap_or(false) {
                break;
            }
            // 予約中に設定の編集が始まった。編集を優先し、受信を戻して適用を待ち直す。
            if !call_host(&host, |h| h.cancel()).await.unwrap_or(false) {
                return Err(self.apply_failed(RESUME_FAILED));
            }
            self.mutate(|s| s.phase = Phase::Waiting);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let launch_host = host.clone();
        let launched = tokio::task::spawn_blocking(move || -> Result<(), String> {
            launch_staged(&staged)?;
            launch_host.cleanup_before_exit();
            // Preserve the running installer. Drop removes staging only on cancellation or failure.
            std::process::exit(0);
        })
        .await;
        if !matches!(launched, Ok(Ok(()))) {
            let restored = call_host(&host, |h| h.cancel()).await.unwrap_or(false);
            return Err(self.apply_failed(if restored {
                "更新インストーラーを起動できませんでした。通知の受信は更新前の状態に戻しました。"
            } else {
                "更新インストーラーを起動できませんでした。通知の受信を戻せなかったため、接続を開始してください。"
            }));
        }
        Ok(())
    }
}

/// 公開済みの2つのフィードを順に読み、現在より新しい版だけ返す。
pub async fn fetch_release(
    client: &reqwest::Client,
    endpoints: &[&str],
    current: &str,
) -> Result<Option<Release>, String> {
    // 「未公開」と言ってよいのは、すべての取得先が 404 のときだけ。通信失敗、5xx、壊れた応答は
    // 次の取得先を試し、全部だめなら「確認できなかった」と伝える。
    let mut missing = true;
    for endpoint in endpoints {
        let response = match client.get(*endpoint).send().await {
            Ok(response) => response,
            Err(_) => {
                missing = false;
                continue;
            }
        };
        if !response.status().is_success() {
            if response.status() != reqwest::StatusCode::NOT_FOUND {
                missing = false;
            }
            continue;
        }
        let Ok(body) = read_limited(response, MAX_FEED_BYTES, |_, _| {}).await else {
            missing = false;
            continue;
        };
        let Ok(feed) = serde_json::from_slice::<Feed>(&body) else {
            missing = false;
            continue;
        };
        // 読めても内容が使えない取得先は、壊れた応答として扱い、
        // 次の取得先を試す。署名とサイズの検証は、ダウンロード後に従来どおり行う。
        let Ok(newer) = is_newer(&feed.version, current) else {
            missing = false;
            continue;
        };
        if !newer {
            return Ok(None);
        }
        let Some(platform) = feed.platforms.get(PLATFORM) else {
            missing = false;
            continue;
        };
        let Ok(url) = reqwest::Url::parse(&platform.url) else {
            missing = false;
            continue;
        };
        if !allowed_download(&url) || platform.signature.trim().is_empty() {
            missing = false;
            continue;
        }
        return Ok(Some(Release {
            version: feed.version,
            notes: feed.notes,
            url,
            signature: platform.signature.clone(),
        }));
    }
    Err(if missing {
        "更新情報がまだ公開されていないか、配布先を利用できません。現在のアプリはそのまま使えます。"
            .into()
    } else {
        "更新を確認できませんでした。通信環境を確認して、あとで再試行してください。".into()
    })
}

fn parse_version(value: &str) -> Result<[u64; 3], String> {
    let parts: Vec<u64> = value
        .trim_start_matches('v')
        .split('.')
        .map(|part| part.parse::<u64>())
        .collect::<Result<_, _>>()
        .map_err(|_| "更新のバージョンが不正です。".to_string())?;
    <[u64; 3]>::try_from(parts).map_err(|_| "更新のバージョンが不正です。".to_string())
}
fn is_newer(candidate: &str, current: &str) -> Result<bool, String> {
    Ok(parse_version(candidate)? > parse_version(current)?)
}

/// 更新を中止したが、止めていた受信を戻せなかったとき。受信が止まったままなので利用者に知らせる。
const RESUME_FAILED: &str =
    "更新の適用を中止しましたが、通知の受信を戻せませんでした。接続を開始してください。";

const MAX_FEED_BYTES: u64 = 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 200 * 1024 * 1024;

/// 申告された長さと累積サイズの両方を上限で止め、署名検証前のメモリ増大を防ぐ。
async fn read_limited(
    mut response: reqwest::Response,
    limit: u64,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, String> {
    let total = response.content_length();
    if total.is_some_and(|length| length > limit) {
        return Err("download".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "download")? {
        if bytes.len() as u64 + chunk.len() as u64 > limit {
            return Err("download".into());
        }
        bytes.extend_from_slice(&chunk);
        progress(chunk.len() as u64, total);
    }
    Ok(bytes)
}

pub async fn download(
    client: &reqwest::Client,
    release: &Release,
    progress: impl FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, String> {
    let response = client
        .get(release.url.clone())
        .timeout(Duration::from_secs(300))
        .send()
        .await
        .map_err(|_| "download")?;
    if !response.status().is_success() {
        return Err("download".into());
    }
    let bytes = read_limited(response, MAX_INSTALLER_BYTES, progress).await?;
    verify(&bytes, &release.signature, PUBLIC_KEY, &release.version)?;
    Ok(bytes)
}

/// minisign署名と、署名済みtrusted commentのバージョンが通知された版と一致することを確認する。
/// 一致を必須にして、署名のない古い版や別の版への差し替えを拒否する。
pub fn verify(
    data: &[u8],
    signature: &str,
    public_key: &str,
    announced: &str,
) -> Result<(), String> {
    let decode = |value: &str| -> Result<String, String> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value)
            .map_err(|_| "signature".to_string())?;
        String::from_utf8(bytes).map_err(|_| "signature".to_string())
    };
    let key = PublicKey::decode(&decode(public_key)?).map_err(|_| "signature".to_string())?;
    let signature = Signature::decode(&decode(signature)?).map_err(|_| "signature".to_string())?;
    key.verify(data, &signature, true)
        .map_err(|_| "signature".to_string())?;
    // 検証後でないとtrusted commentは信用できない。
    let signed = signature
        .trusted_comment()
        .split('\t')
        .find_map(|field| field.strip_prefix("version:"))
        .ok_or("signed version missing")?;
    if parse_version(signed)? == parse_version(announced)? {
        Ok(())
    } else {
        Err("signed version mismatch".into())
    }
}

/// 許可する配布先: github.com のこのリポジトリ(または旧リポジトリ)のReleaseにある -setup.exe のみ。
pub fn allowed_download(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("github.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && (url.path().starts_with(REPOSITORY_PATH)
            || url.path().starts_with(LEGACY_REPOSITORY_PATH))
        && url.path().ends_with("-setup.exe")
}

const STAGED_DIRECTORY_PREFIX: &str = "DiToVR-update-";
const STAGED_INSTALLER_NAME: &str = "DiToVR-setup.exe";

struct StagedInstaller(PathBuf);

impl Drop for StagedInstaller {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        if let Some(parent) = self.0.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// 検証済みのNSISを一時フォルダーへ書き出す(まだ起動しない)。
fn stage_installer(bytes: &[u8]) -> Result<StagedInstaller, String> {
    use std::{fs, io::Write};
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    let mut random = [0u8; 16];
    // SAFETY: The system RNG needs no algorithm handle and writes at most the passed buffer length.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            random.as_mut_ptr(),
            random.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err("更新用の一時フォルダー名を生成できませんでした。".into());
    }
    let directory = std::env::temp_dir().join(format!(
        "{STAGED_DIRECTORY_PREFIX}{:032x}",
        u128::from_le_bytes(random)
    ));
    fs::create_dir(&directory).map_err(|e| e.to_string())?;
    let path = directory.join(STAGED_INSTALLER_NAME);
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_dir(directory);
            return Err(error.to_string());
        }
    };
    let staged = StagedInstaller(path);
    let written = file.write_all(bytes);
    drop(file);
    written.map_err(|e| e.to_string())?;
    Ok(staged)
}

#[cfg(not(feature = "microsoft-store"))]
const STAGED_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

#[cfg(not(feature = "microsoft-store"))]
pub fn cleanup_staged_installers() {
    let _ = std::thread::Builder::new()
        .name("update-cleanup".into())
        .spawn(|| cleanup_staged_installers_in(&std::env::temp_dir(), SystemTime::now()));
}

#[cfg(not(feature = "microsoft-store"))]
fn cleanup_staged_installers_in(root: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .and_then(|name| name.strip_prefix(STAGED_DIRECTORY_PREFIX))
            .is_some_and(|hex| {
                hex.len() == 32
                    && hex
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
        {
            let _ = remove_stale_staged_directory(&entry.path(), now);
        }
    }
}

#[cfg(not(feature = "microsoft-store"))]
fn remove_stale_staged_directory(path: &Path, now: SystemTime) -> std::io::Result<()> {
    use std::{
        fs::{self, OpenOptions},
        os::windows::fs::{MetadataExt, OpenOptionsExt},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_WRITE_DATA,
    };

    let expired = |metadata: &fs::Metadata| {
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && metadata.modified().is_ok_and(|modified| {
                now.duration_since(modified)
                    .is_ok_and(|age| age >= STAGED_RETENTION)
            })
    };
    // Deny writes and replacement while checking and cleaning the directory.
    let directory = OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() || !expired(&metadata) {
        return Ok(());
    }

    let mut children = fs::read_dir(path)?;
    if let Some(child) = children.next() {
        let child = child?;
        if child.file_name() != STAGED_INSTALLER_NAME || children.next().is_some() {
            return Ok(());
        }
        // Windows denies write access while the executable image is mapped.
        // Delete through the same exclusive handle so it cannot be launched in between.
        let installer = OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_DATA)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(child.path())?;
        let metadata = installer.metadata()?;
        if !metadata.is_file() || !expired(&metadata) {
            return Ok(());
        }
        mark_for_removal(&installer)?;
    }
    drop(children);
    mark_for_removal(&directory)
}

#[cfg(not(feature = "microsoft-store"))]
fn mark_for_removal(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };
    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: The file owns a live handle with DELETE access and info matches the class.
    let result = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn installer_parameters(args: impl IntoIterator<Item = std::ffi::OsString>) -> Vec<u16> {
    // Match the restart flags in main. Emit each at most once and pass no raw input to NSIS.
    let flags = ["--setup", "--sound-only", "--normal"];
    let mut present = [false; 3];
    for arg in args {
        if let Some(index) = flags.iter().position(|flag| arg == *flag) {
            present[index] = true;
        }
    }
    let mut parameters = String::from("/P /UPDATE /R");
    if present.contains(&true) {
        parameters.push_str(" /ARGS");
        for (flag, _) in flags
            .into_iter()
            .zip(present)
            .filter(|(_, present)| *present)
        {
            parameters.push(' ');
            parameters.push_str(flag);
        }
    }
    parameters.encode_utf16().chain(Some(0)).collect()
}

/// 書き出し済みのNSISをパッシブで起動する(インストーラーがアプリを再起動する)。
fn launch_staged(staged: &StagedInstaller) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOW};
    let wide = |s: &std::ffi::OsStr| -> Vec<u16> { s.encode_wide().chain(Some(0)).collect() };
    let executable = wide(staged.0.as_os_str());
    let parameters = installer_parameters(std::env::args_os().skip(1));
    // NSIS stores the executable path and parameters in one 1024-unit buffer.
    // Both vectors include a NUL. Account for two quotes and a separating space.
    if executable.len() + parameters.len() + 2 > 1024 {
        return Err("launch".into());
    }
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            wide("open".as_ref()).as_ptr(),
            executable.as_ptr(),
            parameters.as_ptr(),
            std::ptr::null(),
            SW_SHOW,
        )
    };
    if result as isize <= 32 {
        return Err("launch".into());
    }
    Ok(())
}

pub fn migrate_preferences_from(sources: &[&Path], destination: &Path) -> std::io::Result<bool> {
    if destination.try_exists()? {
        return Ok(false);
    }
    for source in sources {
        if source.try_exists()? {
            return migrate_preferences(source, destination);
        }
    }
    Ok(false)
}

pub fn migrate_preferences(previous: &Path, destination: &Path) -> std::io::Result<bool> {
    if destination.try_exists()? {
        return Ok(false);
    }
    let bytes = match std::fs::read(previous) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    serde_json::from_slice::<Preferences>(&bytes)
        .map_err(|_| std::io::Error::other("更新設定の形式が不正です"))?;
    ditovr_core::config::write_generated_file(destination, &bytes)?;
    Ok(true)
}

/// NSISが記録した実際のインストール先と一致するときだけ自動適用する。コピーしたZIP版では更新しない。
fn installed_executable() -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\DiToVR\0"
        .encode_utf16()
        .collect();
    let value: Vec<u16> = "InstallLocation\0".encode_utf16().collect();
    let mut buffer = [0u16; 32768];
    let mut length = std::mem::size_of_val(&buffer) as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut length,
        )
    };
    if result != 0 {
        return false;
    }
    let end = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    let installed = PathBuf::from(String::from_utf16_lossy(&buffer[..end]).trim_matches('"'))
        .join("DiToVR.exe");
    match (
        installed.canonicalize(),
        std::env::current_exe().and_then(|p| p.canonicalize()),
    ) {
        (Ok(installed), Ok(current)) => installed == current,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT_DIRECTORY: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "ditovr-update-test-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn vr_input_reserves_before_commit_and_is_rejected_after_commit() {
        let gate = UpdateGate::default();
        assert!(gate.try_reserve());
        assert!(gate.request_commit());
        assert!(gate.try_begin_vr_input());
        assert!(!gate.publish_editing(false));
        assert!(!gate.is_committed());
        gate.set_vr_editing(false);
        assert!(gate.try_reserve());
        assert!(gate.request_commit());
        assert!(gate.publish_editing(false));
        assert!(!gate.try_begin_vr_input());
    }

    #[test]
    fn gate_reserves_only_when_idle_and_editing_wins_over_a_reservation() {
        let gate = UpdateGate::default();
        assert!(!gate.publish_editing(true));
        assert!(!gate.try_reserve(), "editing blocks the reservation");
        assert!(!gate.publish_editing(false));
        assert!(gate.try_reserve());
        assert!(!gate.try_reserve(), "a reservation is exclusive");
        assert!(
            !gate.publish_editing(false),
            "a clean form keeps the reservation"
        );
        // 予約後に編集が始まったら、画面が予約を取り消し、更新は確定できない。
        assert!(
            !gate.publish_editing(true),
            "the edit is accepted, not blocked"
        );
        assert!(
            !gate.commit(Duration::from_millis(50)),
            "the update must wait"
        );
        gate.release();
        assert!(
            !gate.try_reserve(),
            "release never clears an edit in progress"
        );
        assert!(!gate.publish_editing(false));
        assert!(gate.try_reserve());
    }

    #[test]
    fn commit_gates_ui_actions_until_released() {
        let gate = UpdateGate::default();
        assert!(gate.try_reserve());
        assert!(!gate.is_committed());
        assert!(std::thread::scope(|scope| scope
            .spawn(|| gate.request_commit())
            .join()
            .unwrap()));
        assert!(!gate.is_committed());
        assert!(gate.publish_editing(false));
        assert!(gate.wait_for_commit(Duration::ZERO));
        assert!(gate.is_committed());
        assert!(gate.publish_editing(true));
        gate.release();
        assert!(!gate.is_committed());
        assert!(gate.try_reserve());
    }

    #[test]
    fn an_edit_that_exists_when_the_commit_is_decided_always_wins() {
        let gate = UpdateGate::default();
        assert!(gate.try_reserve());
        assert!(std::thread::scope(|scope| scope
            .spawn(|| gate.request_commit())
            .join()
            .unwrap()));
        assert!(!gate.publish_editing(true));
        assert!(!gate.wait_for_commit(Duration::ZERO));
        gate.release();
        assert!(!gate.try_reserve(), "the editor owns the gate");
    }

    #[test]
    fn commit_gives_up_without_a_responsive_ui_and_keeps_the_reservation() {
        let gate = UpdateGate::default();
        assert!(gate.try_reserve());
        assert!(
            !gate.commit(Duration::from_millis(60)),
            "no UI answered in time"
        );
        assert!(
            !gate.commit(Duration::from_millis(60)),
            "still reserved: retry is allowed"
        );
        gate.release();
        assert!(gate.try_reserve());
    }

    #[test]
    fn vr_editing_blocks_update_reservation_and_commit_until_cleared() {
        let gate = UpdateGate::default();
        assert!(!gate.set_vr_editing(true));
        assert!(!gate.try_reserve(), "VR editing blocks reservation");
        assert!(
            !gate.publish_editing(false),
            "clean desktop does not clear VR editing"
        );
        assert!(!gate.try_reserve());
        assert!(!gate.set_vr_editing(false));
        assert!(gate.try_reserve());

        // VR editing cancels an active commit request.
        assert!(gate.request_commit());
        assert!(!gate.set_vr_editing(true));
        assert!(!gate.publish_editing(false));
        assert!(!gate.wait_for_commit(Duration::ZERO));
        assert!(!gate.is_committed());

        // Clearing VR editing while Desktop is editing keeps the gate blocked.
        assert!(!gate.publish_editing(true));
        assert!(!gate.set_vr_editing(false));
        assert!(!gate.try_reserve());
        assert!(!gate.publish_editing(false));
        assert!(gate.try_reserve());
    }

    /// 指定した生のHTTP応答を1回だけ返すローカルサーバーを起動し、その応答を取得する。
    async fn serve_once(raw: Vec<u8>) -> reqwest::Response {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await;
            let _ = socket.write_all(&raw).await;
            let _ = socket.shutdown().await;
        });
        reqwest::get(format!("http://{address}/")).await.unwrap()
    }

    #[tokio::test]
    async fn bodies_are_bounded_by_declared_length_and_by_streamed_size() {
        let exact = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd".to_vec(),
        )
        .await;
        assert_eq!(read_limited(exact, 4, |_, _| {}).await.unwrap(), b"abcd");
        let declared = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nabcde".to_vec(),
        )
        .await;
        assert!(read_limited(declared, 4, |_, _| {}).await.is_err());
        // Content-Length を持たない応答（接続終了まで続く）でも累積サイズで止まる。
        let streamed =
            serve_once(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabcdefgh".to_vec()).await;
        assert!(read_limited(streamed, 4, |_, _| {}).await.is_err());
    }

    /// 1回だけ応答するローカルのHTTPサーバーを、応答ごとに立てて URL を返す。
    async fn serve_each(responses: Vec<Vec<u8>>) -> Vec<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut urls = Vec::new();
        for raw in responses {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            urls.push(format!("http://{}/", listener.local_addr().unwrap()));
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(&raw).await;
                let _ = socket.shutdown().await;
            });
        }
        urls
    }
    fn http(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn a_broken_first_feed_falls_back_to_the_second_and_only_404_means_unpublished() {
        let download = "https://github.com/Yumiiiiiiiiii/DiToVR/releases/download/v99.0.0/DiToVR_99.0.0_x64-setup.exe";
        let feed = |url: &str, signature: &str| {
            serde_json::json!({
                "version": "99.0.0",
                "platforms": {"windows-x86_64": {"url": url, "signature": signature}},
            })
            .to_string()
        };
        let good = http("200 OK", &feed(download, "sig"));
        let client = reqwest::Client::new();
        for broken in [
            http("500 Internal Server Error", ""),
            http("200 OK", "<html>proxy error</html>"),
            // 読めるが使えない内容（版が不正、この環境向けが無い、場所が不正）も次へ進む。
            http("200 OK", r#"{"version":"invalid","platforms":{}}"#),
            http("200 OK", r#"{"version":"99.0.0","platforms":{}}"#),
            http("200 OK", &feed("not a url", "s")),
            http("200 OK", &feed("https://evil.example/x-setup.exe", "s")),
            http("200 OK", &feed(download, "")),
            http("200 OK", &feed(download, " \t")),
        ] {
            let urls = serve_each(vec![broken, good.clone()]).await;
            let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
            let release = fetch_release(&client, &urls, "0.4.2")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(release.version, "99.0.0");
            assert_eq!(release.url.as_str(), download);
            assert_eq!(release.signature, "sig");
        }
        // すべて 404 のときだけ「未公開」。
        let urls = serve_each(vec![http("404 Not Found", ""), http("404 Not Found", "")]).await;
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        let error = fetch_release(&client, &urls, "0.4.2").await.err().unwrap();
        assert!(error.contains("公開されていない"));
        // 5xx は「未公開」と誤表示しない。
        let urls = serve_each(vec![
            http("503 Service Unavailable", ""),
            http("404 Not Found", ""),
        ])
        .await;
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        let error = fetch_release(&client, &urls, "0.4.2").await.err().unwrap();
        assert!(!error.contains("公開されていない") && error.contains("確認できませんでした"));
    }

    #[test]
    fn staging_creates_distinct_installers() {
        let first = stage_installer(b"first").unwrap();
        let second = stage_installer(b"second").unwrap();
        assert_ne!(first.0.parent(), second.0.parent());
        assert_eq!(std::fs::read(&first.0).unwrap(), b"first");
        assert_eq!(std::fs::read(&second.0).unwrap(), b"second");
    }

    #[test]
    fn installer_relaunch_tail_contains_only_known_flags_once() {
        assert_eq!(
            installer_parameters([]),
            "/P /UPDATE /R"
                .encode_utf16()
                .chain(Some(0))
                .collect::<Vec<_>>()
        );
        let parameters = installer_parameters(
            ["--normal", "--setup", "--sound-only"]
                .into_iter()
                .cycle()
                .take(1024)
                .map(Into::into),
        );
        assert_eq!(
            parameters,
            "/P /UPDATE /R /ARGS --setup --sound-only --normal"
                .encode_utf16()
                .chain(Some(0))
                .collect::<Vec<_>>()
        );
        assert_eq!(parameters.len(), 50);
        assert!(
            include_str!("../installer/DiToVR.nsi")
                .contains(r#"${GetOptions} $R0 "/ARGS" $RelaunchArgs"#)
        );
    }

    #[test]
    fn installer_relaunch_tail_drops_nsis_switches_and_unknown_arguments() {
        let switches = [r"/D=C:\OtherDir", "/NCRC", "/S", "--debug", "--setup /S"];
        assert_eq!(
            installer_parameters(switches.map(Into::into)),
            installer_parameters([])
        );
        assert_eq!(
            installer_parameters(switches.into_iter().chain(["--setup"]).map(Into::into)),
            "/P /UPDATE /R /ARGS --setup"
                .encode_utf16()
                .chain(Some(0))
                .collect::<Vec<_>>()
        );
    }

    #[cfg(not(feature = "microsoft-store"))]
    #[test]
    fn cleanup_only_removes_stale_unlocked_staging_directories() {
        use std::{fs, os::windows::fs::OpenOptionsExt};

        let fixture = TestDirectory::new();
        let root = &fixture.0;
        let make_stage = |suffix: &str| {
            let path = root.join(format!("{STAGED_DIRECTORY_PREFIX}{suffix}"));
            fs::create_dir(&path).unwrap();
            path
        };
        let stale = make_stage(&"a".repeat(32));
        let empty = make_stage(&"b".repeat(32));
        let busy = make_stage(&"c".repeat(32));
        let unrelated = make_stage(&"d".repeat(32));
        let wrong_name = make_stage(&"g".repeat(32));
        let uppercase = make_stage(&"A0".repeat(16));
        let collision = make_stage(&"e".repeat(32));
        fs::create_dir(collision.join(STAGED_INSTALLER_NAME)).unwrap();
        for path in [&stale, &busy, &unrelated, &wrong_name, &uppercase] {
            fs::write(path.join(STAGED_INSTALLER_NAME), b"installer").unwrap();
        }
        fs::write(unrelated.join("keep.txt"), b"keep").unwrap();
        let busy_file = busy.join(STAGED_INSTALLER_NAME);
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&busy_file)
            .unwrap();

        cleanup_staged_installers_in(root, SystemTime::now());
        assert!(stale.join(STAGED_INSTALLER_NAME).is_file());
        assert!(empty.is_dir());
        let later = SystemTime::now() + STAGED_RETENTION + Duration::from_secs(1);
        cleanup_staged_installers_in(root, later);
        assert!(!stale.exists());
        assert!(!empty.exists());
        assert!(busy_file.is_file());
        assert!(unrelated.join(STAGED_INSTALLER_NAME).is_file());
        assert!(wrong_name.join(STAGED_INSTALLER_NAME).is_file());
        assert!(uppercase.join(STAGED_INSTALLER_NAME).is_file());
        assert!(collision.join(STAGED_INSTALLER_NAME).is_dir());
        assert_eq!(fs::read(unrelated.join("keep.txt")).unwrap(), b"keep");

        drop(lock);
        cleanup_staged_installers_in(root, later);
        assert!(!busy.exists());
    }

    #[cfg(not(feature = "microsoft-store"))]
    #[test]
    fn cleanup_preserves_a_staging_junction_and_its_target() {
        use std::{fs, os::windows::fs::MetadataExt};
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        let fixture = TestDirectory::new();
        let root = &fixture.0;
        let target = root.join("junction-target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join(STAGED_INSTALLER_NAME), b"keep").unwrap();
        let junction_name = format!("{STAGED_DIRECTORY_PREFIX}{}", "f".repeat(32));
        let junction = root.join(&junction_name);
        let result = std::process::Command::new("cmd.exe")
            .current_dir(root)
            .args([
                "/d",
                "/c",
                "mklink",
                "/J",
                &junction_name,
                "junction-target",
            ])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");

        let later = SystemTime::now() + STAGED_RETENTION + Duration::from_secs(1);
        cleanup_staged_installers_in(root, later);
        let attributes = fs::symlink_metadata(&junction).unwrap().file_attributes();
        assert_ne!(attributes & FILE_ATTRIBUTE_REPARSE_POINT, 0);
        assert_eq!(
            fs::read(target.join(STAGED_INSTALLER_NAME)).unwrap(),
            b"keep"
        );
        assert_eq!(
            fs::read(junction.join(STAGED_INSTALLER_NAME)).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn dropping_a_staged_installer_cleans_up_only_its_file_and_an_empty_parent() {
        let fixture = TestDirectory::new();
        let directory = fixture.0.join("stage");
        std::fs::create_dir(&directory).unwrap();
        let installer = directory.join("DiToVR-setup.exe");
        let other = directory.join("keep.txt");
        std::fs::write(&installer, b"installer").unwrap();
        std::fs::write(&other, b"keep").unwrap();

        drop(StagedInstaller(installer.clone()));
        assert!(!installer.exists());
        assert_eq!(std::fs::read(&other).unwrap(), b"keep");

        std::fs::remove_file(other).unwrap();
        std::fs::write(&installer, b"installer").unwrap();
        drop(StagedInstaller(installer.clone()));
        assert!(!installer.exists());
        assert!(!directory.exists());
    }

    struct RuntimeHost(crate::runtime::Runtime);
    impl Host for RuntimeHost {
        fn prepare(&self) -> Result<bool, &'static str> {
            self.0.pause_for_update();
            Ok(true)
        }
        fn cancel(&self) -> bool {
            self.0.resume_for_update().is_ok()
        }
    }

    /// 回帰: Host は Runtime::execute（block_on）に届く。Updater のタスク上で直接呼ぶと panic した。
    #[test]
    fn host_callbacks_run_from_an_updater_task_without_nesting_runtimes() {
        let host: Arc<dyn Host> =
            Arc::new(RuntimeHost(crate::runtime::Runtime::preview_for_test()));
        let updater_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let keep_alive = host.clone(); // 実アプリでも Runtime は更新タスクより長く生きる
        let (prepared, cancelled) = updater_rt.block_on(async move {
            tokio::spawn(async move {
                let prepared = call_host(&host, |h| h.prepare()).await;
                let cancelled = call_host(&host, |h| h.cancel()).await;
                (prepared, cancelled)
            })
            .await
            .expect("host callbacks must not panic the updater task")
        });
        assert!(prepared.is_some() && cancelled.is_some());
        drop(keep_alive);
    }

    #[test]
    fn busy_flag_is_released_even_when_the_flow_unwinds() {
        let busy = Arc::new(AtomicBool::new(true));
        let guard = BusyGuard(busy.clone());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = guard;
            panic!("simulated failure");
        }));
        assert!(!busy.load(Ordering::SeqCst));
    }
    use super::*;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Fixture {
        public_key: String,
        signature: String,
        payload: String,
    }
    fn fixture() -> Fixture {
        serde_json::from_str(include_str!("../tests/fixtures/update-signature.json")).unwrap()
    }

    #[test]
    fn signed_download_rejects_tampering_and_version_replay() {
        let f = fixture();
        // 配布済みTauri版と同じ署名fixture: 0.2.1で署名されている。
        assert!(verify(f.payload.as_bytes(), &f.signature, &f.public_key, "0.2.1").is_ok());
        assert!(verify(f.payload.as_bytes(), &f.signature, &f.public_key, "v0.2.1").is_ok());
        let mut tampered = f.payload.as_bytes().to_vec();
        tampered.push(b'!');
        assert!(verify(&tampered, &f.signature, &f.public_key, "0.2.1").is_err());
        assert!(verify(f.payload.as_bytes(), &f.signature, &f.public_key, "0.2.2").is_err());
        assert!(verify(f.payload.as_bytes(), &f.signature, PUBLIC_KEY, "0.2.1").is_err());
    }

    #[test]
    fn only_newer_versions_are_offered_and_never_older_ones() {
        assert!(is_newer("0.3.2", "0.3.1").unwrap());
        assert!(!is_newer("0.3.1", "0.3.1").unwrap());
        assert!(!is_newer("0.2.9", "0.3.1").unwrap());
        assert!(is_newer("0.10.0", "0.9.9").unwrap());
        assert!(is_newer("x", "0.3.1").is_err());
    }

    #[test]
    fn downloads_are_limited_to_this_projects_release_installers() {
        let ok = |u: &str| allowed_download(&reqwest::Url::parse(u).unwrap());
        assert!(ok(
            "https://github.com/Yumiiiiiiiiii/DiToVR/releases/download/v0.3.1/DiToVR_0.3.1_x64-setup.exe"
        ));
        assert!(ok(
            "https://github.com/Yumiiiiiiiiii/discord_To_VR/releases/download/v0.2.2/a-setup.exe"
        ));
        assert!(!ok(
            "http://github.com/Yumiiiiiiiiii/DiToVR/releases/download/v1/a-setup.exe"
        ));
        assert!(!ok(
            "https://evil.example/Yumiiiiiiiiii/DiToVR/releases/download/v1/a-setup.exe"
        ));
        assert!(!ok(
            "https://github.com/Yumiiiiiiiiii/DiToVR/releases/download/v1/a.exe"
        ));
        assert!(!ok(
            "https://github.com/Yumiiiiiiiiii/DiToVR/releases/download/v1/a-setup.exe?x=1"
        ));
    }

    #[test]
    fn preferences_migrate_once_and_never_overwrite() {
        let fixture = TestDirectory::new();
        let (old, new) = (fixture.0.join("old.json"), fixture.0.join("updates.json"));
        std::fs::write(&old, br#"{"auto_update":false}"#).unwrap();
        assert!(migrate_preferences_from(&[&old], &new).unwrap());
        assert_eq!(std::fs::read(&new).unwrap(), br#"{"auto_update":false}"#);
        std::fs::write(&old, br#"{"auto_update":true}"#).unwrap();
        assert!(!migrate_preferences_from(&[&old], &new).unwrap());
        assert_eq!(std::fs::read(&new).unwrap(), br#"{"auto_update":false}"#);
        std::fs::remove_file(&new).unwrap();
        std::fs::write(&old, b"{bad").unwrap();
        assert!(migrate_preferences_from(&[&old], &new).is_err());
    }

    #[test]
    fn store_builds_never_enable_updates_or_network() {
        let dir = std::env::temp_dir().join("ditovr-store-upd.json");
        let u = Updater::with(dir, false, false, true).unwrap();
        let s = u.snapshot();
        assert!(s.store_managed && !s.can_check && !s.auto_update && !s.supported);
        assert!(u.set_auto_update(true).is_err());
    }
}

use crate::diagnostics::{Outcome, Trace};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde::Serialize;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::time::{interval, sleep, timeout, Instant, Interval, MissedTickBehavior};
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message, WebSocketStream};

pub(crate) mod avatar;
mod openvr;
pub mod overlay_placement;
pub mod overlay_present;
pub mod overlay_queue;
pub mod overlay_render;
pub mod overlay_trace;
pub mod routing;
mod session_slots;
pub mod settings_page;
pub mod startup;
pub mod supervisor;

pub use openvr::{
    DashboardEvent, DashboardEventSource, OpenVrDashboard, OpenVrOverlay, OverlayError,
    OverlayTransform, TrackingOrigin,
};

const XSOVERLAY_WS_URL: &str = "ws://127.0.0.1:42070/?client=DiToVR";
const SENDER_NAME: &str = "DiToVR";
const QUEUE_CAPACITY: usize = 64;
/// 受け取ってから配信できる時間。過ぎた通知は表示しない。
pub(crate) const DELIVERY_WINDOW: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const XSOVERLAY_RECONNECT_DELAY: Duration = Duration::from_secs(3);

/// XSOverlay loads custom Ogg clips through UnityWebRequest, which needs a URL.
/// Keep the built-in sound names unchanged and escape local file paths as file URLs.
pub fn notification_audio_path(sound: &str) -> io::Result<String> {
    if matches!(sound, "" | "default" | "error" | "warning") {
        return Ok(sound.into());
    }
    let resolved = crate::audio::pin_notification_sound(sound)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let path = Path::new(&resolved);
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "通知音に使う Ogg ファイルを「ファイルを選ぶ」から選んでください。",
        ));
    }
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ogg"))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "通知音の準備ができていません。設定で音声ファイルを選び直してください。",
        ));
    }
    reqwest::Url::from_file_path(path)
        .map(String::from)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "通知音のファイルパスを確認してください。",
            )
        })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NotificationData<'a> {
    #[serde(rename = "type")]
    msg_type: i32,
    timeout: f64,
    height: i32,
    opacity: f64,
    volume: f64,
    audio_path: &'a str,
    title: &'a str,
    content: &'a str,
    use_base64_icon: bool,
    icon: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WsMessage {
    sender: &'static str,
    target: &'static str,
    command: &'static str,
    json_data: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AudioData<'a> {
    audio_path: &'a str,
    volume: f64,
    spatial: bool,
}

pub struct QueuedNotification {
    pub(crate) title: String,
    pub(crate) content: String,
    icon_url: String,
    icon_fallback: String,
    sender_name: Option<String>,
    /// Which RPC field supplied `sender_name`. Traced instead of the name itself.
    sender_source: &'static str,
    /// Whether the raw title differed from the raw sender name before truncation.
    distinct_title: bool,
    avatar: Option<tokio::sync::watch::Receiver<avatar::Status>>,
    avatar_cache_hit: bool,
    avatar_deadline: Option<std::time::Instant>,
    avatar_presented: bool,
    avatar_refresh_skipped: bool,
    sound_path: String,
    sound_only: Arc<AtomicBool>,
    volume: f64,
    pub(crate) duration: f64,
    expires: Instant,
    gate: Option<crate::discord::receive::NotificationGate>,
    trace: Option<Trace>,
}

impl QueuedNotification {
    fn same_card(&self, other: &Self) -> bool {
        !self.sound_only.load(Ordering::SeqCst)
            && !other.sound_only.load(Ordering::SeqCst)
            && self.card_fields() == other.card_fields()
    }

    fn card_fields(&self) -> (&str, &str, &str, &str, u64, u64) {
        (
            &self.title,
            &self.content,
            &self.icon_url,
            &self.sound_path,
            self.volume.to_bits(),
            self.duration.to_bits(),
        )
    }

    fn finish(&mut self, outcome: Outcome) {
        if let Some(trace) = self.trace.take() {
            trace.record(outcome);
        }
    }
    /// Recheck queued delivery after any work that can outlast the deadline or policy.
    fn check_delivery(&mut self) -> bool {
        self.check_delivery_at(Instant::now().into_std())
    }

    pub(super) fn check_delivery_at(&mut self, now: std::time::Instant) -> bool {
        if self.expires.into_std() <= now {
            self.finish(Outcome::DropExpired);
            return false;
        }
        if !self.allowed() {
            self.finish(Outcome::DropPolicy);
            return false;
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn expires_in(&self) -> Duration {
        self.expires.saturating_duration_since(Instant::now())
    }

    /// Exercises queued policy and output constraints without network, file reads or playback.
    pub fn validate_without_sending(mut self) {
        if !self.check_delivery() {
            return;
        }
        // Diagnostics keep original MP3/WAV paths and deliberately skip conversion.
        // Validate the source setting without claiming that it was decoded or played.
        let valid = if self.sound_only.load(Ordering::SeqCst) {
            !self.sound_path.is_empty()
                && self.volume.is_finite()
                && self.volume > 0.0
                && crate::audio::validate_sound_path(&self.sound_path).is_ok()
        } else {
            self.to_json("").is_ok()
        };
        let outcome = if valid {
            Outcome::Validated
        } else {
            Outcome::DropInvalid
        };
        self.finish(outcome);
    }
    pub(crate) fn allowed(&self) -> bool {
        self.gate.as_ref().is_none_or(|gate| gate.allows())
    }
    fn to_json(&self, icon: &str) -> Result<String, serde_json::Error> {
        self.to_json_for_mode(icon, self.sound_only.load(Ordering::SeqCst))
    }
    fn to_json_for_mode(&self, icon: &str, sound_only: bool) -> Result<String, serde_json::Error> {
        let audio_path = if self.sound_path.is_empty() || self.volume <= 0.0 {
            String::new()
        } else {
            notification_audio_path(&self.sound_path).unwrap_or_else(|error| {
                // An old unsupported sound setting must not discard the message itself.
                eprintln!("⚠️ [XSOverlay] 通知音を使用できません: {error}");
                String::new()
            })
        };
        if sound_only && audio_path.is_empty() {
            return Err(serde_json::Error::io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "通知音のみを使うには、通知音を選び音量を上げてください。",
            )));
        }
        let data = NotificationData {
            msg_type: 1,
            timeout: self.duration,
            height: if self.content.contains('\n') {
                225
            } else {
                175
            },
            opacity: 1.0,
            volume: if audio_path.is_empty() {
                0.0
            } else {
                self.volume.clamp(0.0, 1.0)
            },
            audio_path: &audio_path,
            title: &self.title,
            content: &self.content,
            use_base64_icon: !icon.is_empty(),
            icon: if icon.is_empty() { "default" } else { icon },
        };
        serde_json::to_string(&WsMessage {
            sender: SENDER_NAME,
            target: "xsoverlay",
            command: if sound_only {
                "PlayAudio"
            } else {
                "SendNotification"
            },
            json_data: if sound_only {
                serde_json::to_string(&AudioData {
                    audio_path: &audio_path,
                    volume: data.volume,
                    spatial: false,
                })?
            } else {
                serde_json::to_string(&data)?
            },
        })
    }
}

impl Drop for QueuedNotification {
    fn drop(&mut self) {
        self.finish(Outcome::DropStopped);
    }
}

/// Trace value and precedence marker for a server nickname carried in the RPC event.
pub(crate) const SENDER_SOURCE_RPC_MEMBER: &str = "rpc-member";

/// Sender details used by the native card; XSOverlay keeps its title and icon URL.
pub(crate) struct NativeSender<'a> {
    pub(crate) name: &'a str,
    pub(crate) source: &'static str,
    pub(crate) distinct_title: bool,
    pub(crate) icon_fallback: Option<&'a str>,
    pub(crate) bot: Option<avatar::BotRequest>,
}

#[derive(Clone)]
pub struct XsOverlaySender {
    tx: Sender<QueuedNotification>,
    avatar_cache: Option<Arc<avatar::AvatarCache>>,
    is_connected: Arc<AtomicBool>,
    sound_only: Arc<AtomicBool>,
    gate: Option<crate::discord::receive::NotificationGate>,
    received_at: Option<Instant>,
    trace: Option<Trace>,
    diagnostic_only: bool,
    routing: Option<routing::OverlayRouting>,
}

impl XsOverlaySender {
    pub fn with_sound_only(&self, sound_only: Arc<AtomicBool>) -> Self {
        let mut sender = self.clone();
        sender.sound_only = sound_only;
        sender
    }
    /// キューの受信側が閉じた状態の送信側にして、このハンドルが受信側の終了を妨げないようにする。
    fn detached_from_queue(mut self) -> Self {
        self.tx = mpsc::channel(1).0;
        self
    }
    pub fn sound_only_mode(&self) -> bool {
        self.sound_only.load(Ordering::SeqCst)
    }
    pub fn with_trace(&self, trace: Trace) -> Self {
        let mut sender = self.clone();
        sender.trace = Some(trace);
        sender
    }
    fn record(&self, outcome: Outcome) {
        if let Some(trace) = &self.trace {
            trace.record(outcome);
        }
    }
    pub fn with_notification_gate(&self, gate: crate::discord::receive::NotificationGate) -> Self {
        let mut sender = self.clone();
        sender.gate = Some(gate);
        sender
    }

    /// 保留後に投入する通知の期限を、投入時ではなく受信時刻から数える。
    pub(crate) fn with_received_at(&self, received_at: Instant) -> Self {
        let mut sender = self.clone();
        sender.received_at = Some(received_at);
        sender
    }

    async fn get_base64_icon(&self, url: &str, fallback: &str) -> String {
        let Some((mut receiver, _)) = self
            .avatar_cache
            .as_ref()
            .and_then(|cache| cache.request(url, fallback, None))
        else {
            return String::new();
        };
        // XSOverlay cannot replace an icon later, so its sender task keeps the
        // previous one-second wait. RPC and the native card never wait here.
        let _ = timeout(
            Duration::from_secs(1),
            receiver.wait_for(|status| !matches!(status, avatar::Status::Pending)),
        )
        .await;
        let status = receiver.borrow().clone();
        match status {
            avatar::Status::Ready(profile) => profile.bytes.map_or_else(String::new, |bytes| {
                base64::engine::general_purpose::STANDARD.encode(bytes.as_slice())
            }),
            avatar::Status::Pending | avatar::Status::Failed => String::new(),
        }
    }

    /// Queue immediately. Icon downloads happen in the overlay task, not in RPC.
    pub fn try_send_notification(
        &self,
        title: &str,
        content: &str,
        icon_url: Option<&str>,
        sound_path: &str,
        volume: f64,
        duration: f64,
    ) -> bool {
        self.try_send_with_sender(title, content, icon_url, sound_path, volume, duration, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_send_with_sender(
        &self,
        title: &str,
        content: &str,
        icon_url: Option<&str>,
        sound_path: &str,
        volume: f64,
        duration: f64,
        native_sender: Option<NativeSender<'_>>,
    ) -> bool {
        let (sender_name, sender_source, distinct_title, icon_fallback, bot) = match native_sender {
            Some(sender) => (
                Some(sender.name),
                sender.source,
                sender.distinct_title,
                sender.icon_fallback,
                sender.bot,
            ),
            None => (None, "none", false, None, None),
        };
        if self.gate.as_ref().is_some_and(|gate| !gate.allows()) {
            self.record(Outcome::DropPolicy);
            return false;
        }
        let age = self.received_at.map_or(Duration::ZERO, |at| at.elapsed());
        let remaining = DELIVERY_WINDOW.saturating_sub(age);
        if remaining.is_zero() {
            self.record(Outcome::DropExpired);
            return false;
        }
        let selection = self.routing.as_ref().map(routing::OverlayRouting::borrow);
        let expires = if let Some(queue) = selection
            .as_deref()
            .and_then(routing::Selection::native_queue)
        {
            Instant::from_std(queue.now() + remaining)
        } else {
            Instant::now() + remaining
        };
        let mut notification = QueuedNotification {
            title: title.into(),
            content: content.into(),
            icon_url: icon_url.unwrap_or("").into(),
            icon_fallback: icon_fallback.unwrap_or("").into(),
            sender_name: sender_name.map(str::to_owned),
            sender_source,
            distinct_title,
            avatar: None,
            avatar_cache_hit: false,
            avatar_deadline: None,
            avatar_presented: false,
            avatar_refresh_skipped: false,
            sound_path: sound_path.into(),
            sound_only: self.sound_only.clone(),
            volume,
            duration,
            expires,
            gate: self.gate.clone(),
            trace: self.trace.clone(),
        };
        let tx = if let Some(selection) = selection.as_deref() {
            if let Some(queue) = selection.native_queue() {
                if !self.sound_only_mode() {
                    if let Some((receiver, cache_hit)) =
                        self.avatar_cache.as_ref().and_then(|cache| {
                            cache.request(&notification.icon_url, &notification.icon_fallback, bot)
                        })
                    {
                        notification.avatar = Some(receiver);
                        notification.avatar_cache_hit = cache_hit;
                    }
                }
                return queue.enqueue(notification, || self.record(Outcome::Queued));
            }
            let Some(tx) = selection.ready_queue() else {
                notification.finish(Outcome::DropNoOverlay);
                if selection.xsoverlay_selected() {
                    eprintln!("⚠️ XSOverlay 未接続のため通知を表示できませんでした。");
                }
                return false;
            };
            tx
        } else if self.diagnostic_only || self.is_connected.load(Ordering::SeqCst) {
            &self.tx
        } else {
            notification.finish(Outcome::DropNoOverlay);
            eprintln!("⚠️ XSOverlay 未接続のため通知を表示できませんでした。");
            return false;
        };
        let queued = match tx.try_reserve() {
            Ok(permit) => {
                self.record(Outcome::Queued);
                permit.send(notification);
                true
            }
            Err(_) => {
                notification.finish(Outcome::DropFull);
                eprintln!("⚠️ 通知キューが満杯、または送信タスクが終了しています。");
                false
            }
        };
        queued
    }

    /// Queue immediately. Icon downloads happen in the overlay task, not in RPC.
    pub async fn send_notification(
        &self,
        title: &str,
        content: &str,
        icon_url: Option<&str>,
        sound_path: &str,
        volume: f64,
        duration: f64,
    ) -> bool {
        self.try_send_notification(title, content, icon_url, sound_path, volume, duration)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_notification_with_sender(
        &self,
        title: &str,
        content: &str,
        icon_url: Option<&str>,
        sound_path: &str,
        volume: f64,
        duration: f64,
        native_sender: NativeSender<'_>,
    ) -> bool {
        self.try_send_with_sender(
            title,
            content,
            icon_url,
            sound_path,
            volume,
            duration,
            Some(native_sender),
        )
    }
}

#[cfg(test)]
fn allowed_icon_url(url: &str) -> bool {
    avatar::allowed(url)
}

pub fn create_xsoverlay_channel(
    _http_client: Client,
    sound_only: Arc<AtomicBool>,
) -> (
    XsOverlaySender,
    Receiver<QueuedNotification>,
    Arc<AtomicBool>,
) {
    let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
    let is_connected = Arc::new(AtomicBool::new(false));
    let sender = XsOverlaySender {
        tx,
        avatar_cache: avatar::AvatarCache::new().ok(),
        is_connected: is_connected.clone(),
        sound_only,
        gate: None,
        received_at: None,
        trace: None,
        diagnostic_only: false,
        routing: None,
    };
    (sender, rx, is_connected)
}

/// A local receive-check queue. Never represents an XSOverlay connection.
pub fn create_diagnostic_channel(
    http_client: Client,
    sound_only: Arc<AtomicBool>,
) -> (XsOverlaySender, Receiver<QueuedNotification>) {
    let (mut sender, rx, _) = create_xsoverlay_channel(http_client, sound_only);
    sender.diagnostic_only = true;
    (sender, rx)
}

/// Validate incoming messages in memory without sockets, images or VR output.
pub async fn receive_diagnostic_loop(mut rx: Receiver<QueuedNotification>) {
    while let Some(note) = rx.recv().await {
        note.validate_without_sending();
    }
}

struct ConnectionGuard(Arc<AtomicBool>);
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub async fn xsoverlay_loop(
    rx: Receiver<QueuedNotification>,
    is_connected: Arc<AtomicBool>,
    sender: XsOverlaySender,
) {
    if cfg!(test) {
        let mut rx = rx;
        while rx.recv().await.is_some() {}
        return;
    }
    xsoverlay_loop_at(rx, is_connected, sender, XSOVERLAY_WS_URL).await;
}

fn ping_interval() -> Interval {
    let mut ping = interval(Duration::from_secs(10));
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ping
}

const BUILTIN_SOUND_TTL: Duration = Duration::from_secs(3 * 60);

async fn cached_builtin_sound(
    sounds: &mut HashMap<String, (std::path::PathBuf, Instant)>,
    name: &str,
    lookup: impl FnOnce() -> Option<std::path::PathBuf> + Send + 'static,
) -> Option<String> {
    let cached = sounds
        .remove(name)
        .filter(|(_, expires)| Instant::now() < *expires);
    let (path, expires) = tokio::task::spawn_blocking(move || {
        if let Some((path, expires)) = cached.filter(|(path, _)| path.is_file()) {
            return Some((path, Some(expires)));
        }
        lookup().map(|path| (path, None))
    })
    .await
    .ok()??;
    let result = path.to_string_lossy().into_owned();
    sounds.insert(
        name.to_owned(),
        (
            path,
            expires.unwrap_or_else(|| Instant::now() + BUILTIN_SOUND_TTL),
        ),
    );
    Some(result)
}

async fn xsoverlay_loop_at(
    rx: Receiver<QueuedNotification>,
    is_connected: Arc<AtomicBool>,
    sender: XsOverlaySender,
    url: &str,
) {
    xsoverlay_loop_with(rx, is_connected, sender, || async {
        connect_async(url).await.map(|(stream, _)| stream)
    })
    .await;
}

async fn xsoverlay_loop_with<S, F>(
    mut rx: Receiver<QueuedNotification>,
    is_connected: Arc<AtomicBool>,
    sender: XsOverlaySender,
    mut connect: impl FnMut() -> F,
) where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = Result<WebSocketStream<S>, tokio_tungstenite::tungstenite::Error>>,
{
    let _guard = ConnectionGuard(is_connected.clone());
    // 受信側は自分用の送信側を持つと、外部の送信側が全て閉じても終了できない。
    // 接続通知は弱い参照から一時的に送信側を作って送る。
    let notice_queue = sender.tx.downgrade();
    let sender = sender.detached_from_queue();
    loop {
        match timeout(SEND_TIMEOUT, connect()).await {
            Ok(Ok(ws_stream)) => {
                is_connected.store(true, Ordering::SeqCst);
                println!("✅ [XSOverlay] 接続しました。Discord の接続状態は別途表示されます。");
                if !sender.sound_only_mode() {
                    if let Some(tx) = notice_queue.upgrade() {
                        let mut notice = sender.clone();
                        notice.tx = tx;
                        notice
                            .send_notification(
                                SENDER_NAME,
                                "XSOverlay に接続しました",
                                None,
                                "",
                                0.0,
                                5.0,
                            )
                            .await;
                    }
                }
                let (mut ws_tx, mut ws_rx) = ws_stream.split();
                let mut ping_interval = ping_interval();
                // A new connection may belong to a restarted or relocated XSOverlay.
                let mut builtin_sounds = HashMap::new();
                loop {
                    tokio::select! {
                        queued = rx.recv() => {
                            let Some(mut notification) = queued else { return };
                            if !notification.check_delivery() { continue; }
                            let icon = if sender.sound_only_mode() { String::new() } else { sender.get_base64_icon(&notification.icon_url, &notification.icon_fallback).await };
                            // The user may switch modes during an icon download.
                            if !notification.check_delivery() { continue; }
                            let mut sound_only = sender.sound_only_mode();
                            if sound_only {
                                if notification.sound_path.is_empty() || notification.volume <= 0.0 {
                                    notification.finish(Outcome::DropInvalid);
                                    continue;
                                }
                                if matches!(notification.sound_path.as_str(), "default" | "error" | "warning") {
                                    let sound = notification.sound_path.clone();
                                    let path = cached_builtin_sound(&mut builtin_sounds, &notification.sound_path, move || {
                                        crate::system::xsoverlay_sound_file(&sound)
                                    }).await;
                                    if !notification.check_delivery() { continue; }
                                    // Use the original sound name if visual notifications were enabled during lookup.
                                    sound_only = sender.sound_only_mode();
                                    if sound_only {
                                        let Some(path) = path else {
                                            eprintln!("⚠️ XSOverlay の標準音を読み込めません。通知音のファイルを選んでください。");
                                            notification.finish(Outcome::DropInvalid);
                                            continue;
                                        };
                                        notification.sound_path = path;
                                    }
                                }
                            }
                            let Ok(json) = notification.to_json_for_mode(&icon, sound_only) else { notification.finish(Outcome::DropInvalid); continue };
                            if !matches!(timeout(SEND_TIMEOUT,
                                ws_tx.send(Message::Text(json.into()))).await, Ok(Ok(()))) {
                                notification.finish(Outcome::DropSendFailed);
                                break;
                            }
                            notification.finish(Outcome::Sent);
                        }
                        _ = ping_interval.tick() => {
                            if !matches!(timeout(SEND_TIMEOUT,
                                ws_tx.send(Message::Ping(Vec::new().into()))).await, Ok(Ok(()))) {
                                break;
                            }
                        }
                        event = ws_rx.next() => {
                            match event {
                                Some(Ok(Message::Ping(bytes))) => {
                                    if !matches!(timeout(SEND_TIMEOUT,
                                        ws_tx.send(Message::Pong(bytes))).await, Ok(Ok(()))) {
                                        break;
                                    }
                                }
                                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                                _ => {}
                            }
                        }
                    }
                }
                is_connected.store(false, Ordering::SeqCst);
                eprintln!(
                    "⚠️ [XSOverlay] 切断されました。{} 秒後に再接続します。",
                    XSOVERLAY_RECONNECT_DELAY.as_secs()
                );
            }
            _ => {
                is_connected.store(false, Ordering::SeqCst);
                eprintln!("⚠️ [XSOverlay] 接続待機中。XSOverlay と通知用 WebSocket の設定を確認してください。");
            }
        }
        // Do not replay messages from a disconnected session.
        while let Ok(mut notification) = rx.try_recv() {
            notification.finish(Outcome::DropDisconnected);
        }
        if rx.is_closed() {
            return; // 送信側が全て閉じたので、再接続を続ける意味がない。
        }
        sleep(XSOVERLAY_RECONNECT_DELAY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) struct TestSound(std::path::PathBuf);
    impl TestSound {
        pub(super) fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("ditovr sound #1 % {}.ogg", uuid::Uuid::new_v4()));
            let source = path.with_extension("mp3");
            std::fs::write(
                &source,
                include_bytes!("../../tests/fixtures/audio/sine-1ch.mp3"),
            )
            .unwrap();
            let cache = path.with_extension("cache");
            let prepared = crate::audio::prepare_sound(source.to_str().unwrap(), &cache).unwrap();
            std::fs::copy(prepared, &path).unwrap();
            std::fs::remove_file(source).unwrap();
            std::fs::remove_dir_all(cache).unwrap();
            #[cfg(windows)]
            let path = {
                let canonical = std::fs::canonicalize(&path).unwrap();
                let plain = canonical.to_str().unwrap().strip_prefix(r"\\?\").unwrap();
                std::path::PathBuf::from(plain)
            };
            Self(path)
        }
        pub(super) fn path(&self) -> &str {
            self.0.to_str().unwrap()
        }
    }
    impl Drop for TestSound {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test]
    async fn replacement_notifier_uses_new_sound_volume_and_timeout_with_retained_sender() {
        let (sender, mut rx) =
            create_diagnostic_channel(Client::new(), Arc::new(AtomicBool::new(false)));
        let old = crate::config::Config {
            notification_sound: "default".into(),
            notification_volume: 0.2,
            notification_timeout: 3.0,
            ..Default::default()
        };
        let mut notifier =
            crate::discord::notifier::DiscordRPCNotifier::new(old, sender.clone(), Client::new());
        notifier.inject_test_notification(false, "123").await;
        let first = rx.recv().await.unwrap();
        assert_eq!(
            (first.sound_path.as_str(), first.volume, first.duration),
            ("default", 0.2, 3.0)
        );
        let next = crate::config::Config {
            notification_sound: "message".into(),
            notification_volume: 0.43,
            notification_timeout: 8.0,
            ..Default::default()
        };
        let mut replacement =
            crate::discord::notifier::DiscordRPCNotifier::new(next, sender, Client::new());
        replacement.inject_test_notification(false, "123").await;
        let second = rx.recv().await.unwrap();
        assert_eq!(
            (second.sound_path.as_str(), second.volume, second.duration),
            ("message", 0.43, 8.0)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ping_waits_a_full_interval_after_a_missed_tick() {
        let mut ping = ping_interval();
        ping.tick().await;
        tokio::time::advance(Duration::from_secs(35)).await;
        ping.tick().await;
        let resumed = Instant::now();
        assert_eq!(ping.tick().await - resumed, Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn built_in_sound_lookup_retries_misses_and_refreshes_expired_or_removed_files() {
        let root = std::env::temp_dir().join(format!("ditovr-sound-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let old = root.join("old.ogg");
        let new = root.join("new.ogg");
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        let mut sounds = HashMap::new();
        assert_eq!(
            cached_builtin_sound(&mut sounds, "default", || None).await,
            None
        );
        let first = old.clone();
        let default = cached_builtin_sound(&mut sounds, "default", move || Some(first)).await;
        assert_eq!(default, Some(old.to_string_lossy().into_owned()));
        tokio::time::advance(BUILTIN_SOUND_TTL - Duration::from_secs(1)).await;
        assert_eq!(
            cached_builtin_sound(&mut sounds, "default", || panic!("cache should be valid")).await,
            default
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        let replacement = new.clone();
        assert_eq!(
            cached_builtin_sound(&mut sounds, "default", move || Some(replacement)).await,
            Some(new.to_string_lossy().into_owned())
        );
        std::fs::remove_file(&new).unwrap();
        let fallback = old.clone();
        assert_eq!(
            cached_builtin_sound(&mut sounds, "default", move || Some(fallback)).await,
            default
        );
        std::fs::remove_file(old).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
    use crate::diagnostics::{Diagnostics, Source};

    #[tokio::test]
    async fn diagnostic_queue_never_reports_a_connection_and_stops_when_senders_close() {
        // --debug: 診断用のキューは XSOverlay 接続を表さず、送信側が閉じれば終了する。
        let (sender, rx) =
            create_diagnostic_channel(Client::new(), Arc::new(AtomicBool::new(false)));
        assert!(
            !sender.is_connected.load(Ordering::SeqCst),
            "never a VR connection"
        );
        let task = tokio::spawn(receive_diagnostic_loop(rx));
        assert!(sender.send_notification("t", "c", None, "", 0.0, 1.0).await);
        drop(sender);
        assert!(
            timeout(Duration::from_secs(2), task).await.is_ok(),
            "loop ends after the last sender"
        );
    }

    #[tokio::test]
    async fn worker_exits_when_every_external_sender_is_dropped() {
        use tokio::net::TcpListener;
        // 接続中: 受信側が閉じたら終了する（接続通知用の送信側が終了を妨げない）。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while ws.next().await.is_some() {}
        });
        let (sender, rx, connected) =
            create_xsoverlay_channel(Client::new(), Arc::new(AtomicBool::new(false)));
        let loop_sender = sender.clone();
        let task = tokio::spawn(async move {
            xsoverlay_loop_at(rx, connected, loop_sender, &format!("ws://{address}")).await;
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(sender);
        assert!(
            timeout(Duration::from_secs(5), task).await.is_ok(),
            "connected worker must stop"
        );
        peer.abort();

        // 接続できない間（再接続待ち）でも、送信側が全て閉じていれば終了する。
        let (sender, rx, connected) =
            create_xsoverlay_channel(Client::new(), Arc::new(AtomicBool::new(false)));
        let loop_sender = sender.clone();
        let task = tokio::spawn(async move {
            xsoverlay_loop_with(rx, connected, loop_sender, || async {
                Err::<WebSocketStream<tokio::io::DuplexStream>, _>(
                    tokio_tungstenite::tungstenite::Error::Io(std::io::Error::from(
                        std::io::ErrorKind::ConnectionRefused,
                    )),
                )
            })
            .await;
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(sender);
        assert!(
            timeout(Duration::from_secs(8), task).await.is_ok(),
            "waiting worker must stop"
        );
    }

    #[tokio::test]
    async fn pending_notifications_switch_to_audio_only_without_visual_payloads() {
        let sound_file = TestSound::new();
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            loop {
                if let Some(Ok(Message::Text(bytes))) = ws.next().await {
                    return serde_json::from_str::<serde_json::Value>(&bytes).unwrap();
                }
            }
        });
        let mode = Arc::new(AtomicBool::new(false));
        let (sender, rx, connected) =
            create_xsoverlay_channel(Client::new(), Arc::new(AtomicBool::new(false)));
        let sender = sender.with_sound_only(mode.clone());
        connected.store(true, Ordering::SeqCst);
        let path = sound_file.path();
        assert!(
            sender
                .send_notification(
                    "private-name",
                    "private-message",
                    Some("https://cdn.discordapp.com/private-icon.png"),
                    path,
                    0.6,
                    7.0
                )
                .await
        );
        // The mode is read immediately before sending, including already queued events.
        mode.store(true, Ordering::SeqCst);
        let task = tokio::spawn(async move {
            xsoverlay_loop_at(rx, connected, sender, &format!("ws://{address}")).await;
        });
        let envelope = timeout(Duration::from_secs(3), peer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(envelope["command"], "PlayAudio");
        let data: serde_json::Value =
            serde_json::from_str(envelope["jsonData"].as_str().unwrap()).unwrap();
        assert_eq!(data.as_object().unwrap().len(), 3);
        assert_eq!(data["volume"], 0.6);
        assert_eq!(data["spatial"], false);
        assert_eq!(
            reqwest::Url::parse(data["audioPath"].as_str().unwrap())
                .unwrap()
                .to_file_path()
                .unwrap(),
            Path::new(path)
        );
        for absent in [
            "title",
            "content",
            "icon",
            "timeout",
            "private-name",
            "private-message",
            "private-icon",
        ] {
            assert!(!envelope.to_string().contains(absent));
        }
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn the_delivery_window_starts_when_the_notification_was_received() {
        let (sender, mut rx) =
            create_diagnostic_channel(Client::new(), Arc::new(AtomicBool::new(false)));
        let ago = |seconds| Instant::now() - Duration::from_secs(seconds);
        let send = |sender: &XsOverlaySender| {
            sender.try_send_notification("test", "test", None, "default", 0.5, 5.0)
        };
        assert!(!send(&sender.with_received_at(ago(15))));
        assert!(rx.try_recv().is_err());
        assert!(send(&sender.with_received_at(ago(10))));
        assert!(rx.try_recv().unwrap().expires_in() <= Duration::from_secs(5));
        assert!(send(&sender));
        assert!(rx.try_recv().unwrap().expires_in() > Duration::from_secs(14));
    }

    #[tokio::test]
    async fn audio_only_keeps_policy_and_expiry_checks_and_rejects_silent_events() {
        use crate::{
            config::Config,
            discord::receive::{ReceiveControl, ReceiveMode},
        };
        let log = Diagnostics::default();
        let (sender, mut rx) =
            create_diagnostic_channel(Client::new(), Arc::new(AtomicBool::new(false)));
        let control = ReceiveControl::new(&Config::default());
        let sender = sender
            .with_sound_only(Arc::new(AtomicBool::new(true)))
            .with_trace(log.trace(Source::Simulation))
            .with_notification_gate(control.gate(Some("100"), false));
        assert!(
            sender
                .send_notification("test", "test", None, "default", 0.5, 5.0)
                .await
        );
        let mut expired = rx.recv().await.unwrap();
        expired.expires = Instant::now();
        expired.validate_without_sending();
        assert!(
            sender
                .send_notification("test", "test", None, "default", 0.5, 5.0)
                .await
        );
        control.set_mode(ReceiveMode::Whitelist);
        rx.recv().await.unwrap().validate_without_sending();
        assert!(
            !sender
                .send_notification("test", "test", None, "default", 0.5, 5.0)
                .await
        );
        control.set_mode(ReceiveMode::Normal);
        for (sound, volume) in [("", 0.5), ("default", 0.0), (r"C:\unsupported.txt", 0.5)] {
            assert!(
                sender
                    .send_notification("test", "test", None, sound, volume, 5.0)
                    .await
            );
            rx.recv().await.unwrap().validate_without_sending();
        }
        for sound in ["default", r"C:\original.mp3", r"C:\original.wav"] {
            assert!(
                sender
                    .send_notification("test", "test", None, sound, 0.5, 5.0)
                    .await
            );
            rx.recv().await.unwrap().validate_without_sending();
        }
        let snapshot = log.snapshot();
        assert_eq!(snapshot.tests.sent, 0);
        assert_eq!(snapshot.tests.validated, 3);
        for outcome in [
            Outcome::DropExpired,
            Outcome::DropPolicy,
            Outcome::DropInvalid,
        ] {
            assert!(snapshot.events.iter().any(|event| event.outcome == outcome));
        }
    }

    #[tokio::test]
    async fn custom_audio_reaches_websocket_as_an_escaped_file_url() {
        let sound_file = TestSound::new();
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            loop {
                if let Some(Ok(Message::Text(bytes))) = ws.next().await {
                    let envelope: serde_json::Value = serde_json::from_str(&bytes).unwrap();
                    let data: serde_json::Value =
                        serde_json::from_str(envelope["jsonData"].as_str().unwrap()).unwrap();
                    if data["title"] == "audio-test" {
                        return (envelope, data);
                    }
                }
            }
        });
        let (sender, rx, connected) =
            create_xsoverlay_channel(Client::new(), Arc::new(AtomicBool::new(false)));
        let loop_sender = sender.clone();
        let loop_connected = connected.clone();
        let task = tokio::spawn(async move {
            xsoverlay_loop_at(rx, loop_connected, loop_sender, &format!("ws://{address}")).await;
        });
        timeout(Duration::from_secs(3), async {
            while !connected.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let path = sound_file.path();
        assert!(
            sender
                .send_notification("audio-test", "test", None, path, 0.65, 8.0)
                .await
        );
        let (envelope, data) = timeout(Duration::from_secs(3), peer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(envelope["command"], "SendNotification");
        assert_eq!(data["volume"], 0.65);
        assert_eq!(data["timeout"], 8.0);
        let url = reqwest::Url::parse(data["audioPath"].as_str().unwrap()).unwrap();
        assert_eq!(url.scheme(), "file");
        assert!(url.fragment().is_none());
        assert!(url.query().is_none());
        assert_eq!(url.to_file_path().unwrap(), Path::new(path));
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn builtin_and_muted_sounds_preserve_xsoverlay_semantics() {
        let (sender, mut rx, connected) =
            create_xsoverlay_channel(Client::new(), Arc::new(AtomicBool::new(false)));
        connected.store(true, Ordering::SeqCst);
        for (sound, volume, expected_path, expected_volume) in [
            ("default", 0.7, "default", 0.7),
            ("error", 0.5, "error", 0.5),
            ("warning", 0.5, "warning", 0.5),
            ("", 0.7, "", 0.0),
            (r"C:\sound.ogg", 0.0, "", 0.0),
            (r"C:\sound.mp3", 0.7, "", 0.0),
        ] {
            assert!(
                sender
                    .send_notification("test", "test", None, sound, volume, 5.0)
                    .await
            );
            let queued = rx.recv().await.unwrap();
            let envelope: serde_json::Value =
                serde_json::from_str(&queued.to_json("").unwrap()).unwrap();
            let data: serde_json::Value =
                serde_json::from_str(envelope["jsonData"].as_str().unwrap()).unwrap();
            assert_eq!(data["audioPath"], expected_path);
            assert_eq!(data["volume"], expected_volume);
        }
        for path in [
            "file",
            "relative.ogg",
            r"C:\sound.mp3",
            r"C:\sound.wav",
            "https://example.com/sound.ogg",
        ] {
            assert!(notification_audio_path(path).is_err());
        }
    }

    #[test]
    fn relative_notification_audio_path_error_names_the_file_picker() {
        let error = notification_audio_path("relative.ogg")
            .unwrap_err()
            .to_string();
        assert!(error.contains("ファイルを選ぶ"));
        assert!(!error.contains("参照"));
    }

    #[tokio::test]
    async fn debug_send_records_websocket_success_without_exposing_payloads() {
        let sound_file = TestSound::new();
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut messages = Vec::new();
            while messages.is_empty() {
                if let Some(Ok(Message::Text(bytes))) = ws.next().await {
                    messages.push(bytes);
                }
            }
            messages
        });
        let sound_only = Arc::new(AtomicBool::new(true));
        let log = Diagnostics::default();
        let (sender, rx, connected) = create_xsoverlay_channel(Client::new(), sound_only);
        let sender = sender.with_trace(log.trace(Source::System));
        let loop_sender = sender.clone();
        let loop_connected = connected.clone();
        let task = tokio::spawn(async move {
            xsoverlay_loop_at(rx, loop_connected, loop_sender, &format!("ws://{address}")).await;
        });
        timeout(Duration::from_secs(3), async {
            while !connected.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut notifier = crate::discord::notifier::DiscordRPCNotifier::new(
            crate::config::Config {
                notification_sound: sound_file.path().into(),
                notification_volume: 0.5,
                ..crate::config::Config::default()
            },
            sender,
            Client::new(),
        )
        .with_trace(log.trace(Source::Live));
        notifier.inject_test_notification(false, "100").await;
        let messages = timeout(Duration::from_secs(3), peer)
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(3), async {
            while log.snapshot().live.sent != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let snapshot = log.snapshot();
        assert_eq!(snapshot.live.received, 1);
        assert_eq!(snapshot.live.queued, 1);
        assert_eq!(snapshot.live.sent, 1);
        assert_eq!(snapshot.tests.received, 0);
        let json: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
        let data: serde_json::Value =
            serde_json::from_str(json["jsonData"].as_str().unwrap()).unwrap();
        assert_eq!(json["command"], "PlayAudio");
        assert!(data.get("title").is_none());
        assert!(data.get("content").is_none());
        let metadata = serde_json::to_string(&snapshot).unwrap();
        assert!(!metadata.contains("テスト用サンプル"));
        assert!(!metadata.contains("新しいメッセージ"));
        assert!(!metadata.contains("channel"));
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn debug_queue_reports_disconnection_and_final_policy_changes() {
        use crate::{
            config::Config,
            discord::receive::{ReceiveControl, ReceiveMode},
        };
        let log = Diagnostics::default();
        let (sender, mut rx, connected) =
            create_xsoverlay_channel(Client::new(), Arc::new(AtomicBool::new(false)));
        let control = ReceiveControl::new(&Config::default());
        let sender = sender
            .with_trace(log.trace(Source::Live))
            .with_notification_gate(control.gate(Some("100"), false));
        assert!(
            !sender
                .send_notification("dummy", "dummy", None, "", 0.0, 5.0)
                .await
        );
        connected.store(true, Ordering::SeqCst);
        assert!(
            sender
                .send_notification("dummy", "dummy", None, "", 0.0, 5.0)
                .await
        );
        control.set_mode(ReceiveMode::Whitelist);
        rx.recv().await.unwrap().validate_without_sending();
        let snapshot = log.snapshot();
        assert_eq!(snapshot.live.dropped, 2);
        assert_eq!(snapshot.live.sent, 0);
        assert!(snapshot
            .events
            .iter()
            .any(|e| e.outcome == Outcome::DropPolicy));
        assert!(snapshot
            .events
            .iter()
            .any(|e| e.outcome == Outcome::DropNoOverlay));
    }

    #[test]
    fn icon_downloads_only_use_discord_https_hosts() {
        assert!(allowed_icon_url(
            "https://cdn.discordapp.com/avatars/1/2.png"
        ));
        for url in [
            "http://cdn.discordapp.com/a.png",
            "https://127.0.0.1/a.png",
            "https://cdn.discordapp.com.evil.example/a.png",
            "file:///C:/secret",
            "https://user:pass@cdn.discordapp.com/a.png",
        ] {
            assert!(!allowed_icon_url(url));
        }
    }

    #[tokio::test]
    async fn sound_only_toggle_hides_queued_payload_and_bounds_queue() {
        let sound_file = TestSound::new();
        let sound_only = Arc::new(AtomicBool::new(false));
        let (sender, mut rx, connected) =
            create_xsoverlay_channel(Client::new(), sound_only.clone());
        connected.store(true, Ordering::SeqCst);
        assert!(
            sender
                .send_notification(
                    "Alice",
                    "Private Server / #private-channel\nsecret",
                    None,
                    sound_file.path(),
                    0.8,
                    8.0
                )
                .await
        );
        let queued = rx.recv().await.unwrap();
        let original: serde_json::Value =
            serde_json::from_str(&queued.to_json("").unwrap()).unwrap();
        let data: serde_json::Value =
            serde_json::from_str(original["jsonData"].as_str().unwrap()).unwrap();
        assert_eq!(data["height"], 225);
        sound_only.store(true, Ordering::SeqCst);
        let envelope: serde_json::Value =
            serde_json::from_str(&queued.to_json("").unwrap()).unwrap();
        let data: serde_json::Value =
            serde_json::from_str(envelope["jsonData"].as_str().unwrap()).unwrap();
        assert_eq!(envelope["command"], "PlayAudio");
        assert!(data.get("title").is_none());
        assert!(data.get("timeout").is_none());
        assert_eq!(data["volume"], 0.8);
        assert!(!envelope.to_string().contains("secret"));
        assert!(!envelope.to_string().contains("Private Server"));
        assert!(!envelope.to_string().contains("private-channel"));
        for _ in 0..QUEUE_CAPACITY {
            assert!(
                sender
                    .send_notification("Alice", "secret", None, sound_file.path(), 0.8, 5.0)
                    .await
            );
        }
        assert!(
            !sender
                .send_notification("Alice", "secret", None, sound_file.path(), 0.8, 5.0)
                .await
        );
        let queued = rx.recv().await.unwrap();
        let payload = queued.to_json("").unwrap();
        assert!(!payload.contains("Alice"));
        assert!(!payload.contains("secret"));
        connected.store(false, Ordering::SeqCst);
        assert!(
            !sender
                .send_notification("Alice", "secret", None, sound_file.path(), 0.8, 5.0)
                .await
        );
    }
}

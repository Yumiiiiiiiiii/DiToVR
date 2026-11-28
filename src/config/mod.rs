pub mod schema;
mod storage;
pub(crate) use storage::atomic_write;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

// UI mode changes and OAuth refresh run on different threads. Keep every
// read/modify/write transaction together so neither discards the other's data.
static WRITE_LOCK: Mutex<()> = Mutex::new(());
static CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Desktop hosts can use their per-user application directory, including OAuth writes.
pub fn set_config_path(path: PathBuf) -> io::Result<()> {
    CONFIG_PATH
        .set(path)
        .map_err(|_| io::Error::other("設定の保存先は既に指定されています。"))
}

pub fn migrate_config_at(previous: &Path, destination: &Path) -> io::Result<bool> {
    let _guard = write_lock()?;
    if destination.exists() || !previous.exists() {
        return Ok(false);
    }
    let mut raw = read_document(previous)?;
    decode_config(&raw)?;
    storage::protect_secrets(&mut raw)?;
    storage::atomic_write(destination, &serde_json::to_vec_pretty(&raw)?)?;
    Ok(true)
}
fn write_lock() -> io::Result<MutexGuard<'static, ()>> {
    WRITE_LOCK
        .lock()
        .map_err(|_| io::Error::other("設定保存の状態を確認できません。再起動してください。"))
}

/// Atomically write a non-config generated file (audio cache, update preferences, …).
pub fn write_generated_file(path: &Path, content: &[u8]) -> io::Result<()> {
    storage::atomic_write(path, content)
}

const DEFAULT_CLIENT_ID: &str = "YOUR_CLIENT_ID_HERE";
const DEFAULT_CLIENT_SECRET: &str = "YOUR_CLIENT_SECRET_HERE";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

/// Notification overlay backend preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayMode {
    Auto,
    Native,
    #[default]
    Xsoverlay,
    Disabled,
}

/// Coordinate frame for native overlay placement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayAnchor {
    #[default]
    Hmd,
    Left,
    Right,
    World,
}

/// Debug is deliberately omitted: this struct contains decrypted credentials.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(rename = "THEME")]
    pub theme: ThemePreference,
    #[serde(rename = "CLIENT_ID")]
    pub client_id: String,
    #[serde(rename = "CLIENT_SECRET")]
    pub client_secret: String,
    #[serde(rename = "REDIRECT_URI")]
    pub redirect_uri: String,
    #[serde(rename = "NOTIFICATION_SOUND")]
    pub notification_sound: String,
    #[serde(rename = "NOTIFICATION_SOUND_ONLY")]
    pub notification_sound_only: bool,
    #[serde(rename = "NOTIFICATION_VOLUME")]
    pub notification_volume: f64,
    #[serde(rename = "NOTIFICATION_TIMEOUT")]
    pub notification_timeout: f64,
    #[serde(rename = "MAX_TITLE_LENGTH")]
    pub max_title_length: usize,
    #[serde(rename = "MAX_CONTENT_LENGTH")]
    pub max_content_length: usize,
    #[serde(rename = "LOG_MESSAGE_CONTENT")]
    pub log_message_content: bool,
    #[serde(rename = "AUTO_EXIT_WITH_VR")]
    pub auto_exit_with_vr: bool,
    #[serde(rename = "XSOVERLAY_RECOVERY")]
    pub xsoverlay_recovery: bool,
    #[serde(rename = "XSOVERLAY_RECOVERY_ONLY_WHILE_STEAMVR")]
    pub xsoverlay_recovery_only_while_steamvr: bool,
    #[serde(rename = "XSOVERLAY_RECOVERY_DELAY_SECS")]
    pub xsoverlay_recovery_delay_secs: u32,
    #[serde(rename = "XSOVERLAY_RECOVERY_MAX_RESTARTS")]
    pub xsoverlay_recovery_max_restarts: u32,
    #[serde(rename = "OVERLAY_MODE")]
    pub overlay_mode: OverlayMode,
    #[serde(rename = "OVERLAY_ANCHOR")]
    pub overlay_anchor: OverlayAnchor,
    #[serde(rename = "OVERLAY_X")]
    pub overlay_x: f64,
    #[serde(rename = "OVERLAY_Y")]
    pub overlay_y: f64,
    #[serde(rename = "OVERLAY_Z")]
    pub overlay_z: f64,
    #[serde(rename = "OVERLAY_WIDTH_M")]
    pub overlay_width_m: f64,
    #[serde(rename = "OVERLAY_SCALE")]
    pub overlay_scale: f64,
    #[serde(rename = "OVERLAY_ROTATION_DEG")]
    pub overlay_rotation_deg: f64,
    #[serde(rename = "OVERLAY_OPACITY")]
    pub overlay_opacity: f64,
    #[serde(rename = "OVERLAY_DISTANCE_M")]
    pub overlay_distance_m: f64,
    #[serde(rename = "WHITELIST_CHANNEL_IDS")]
    pub whitelist_channel_ids: Vec<String>,
    #[serde(rename = "RECEIVE_MODE")]
    pub receive_mode: crate::discord::receive::ReceiveMode,
    #[serde(rename = "BOT_TOKEN")]
    pub bot_token: String,
    #[serde(rename = "BOT_GUILD_ID")]
    pub bot_guild_id: String,
    #[serde(rename = "BOT_USER_ID")]
    pub bot_user_id: String,
    #[serde(rename = "ACCESS_TOKEN")]
    pub access_token: String,
    #[serde(rename = "REFRESH_TOKEN")]
    pub refresh_token: String,
    #[serde(
        rename = "ONBOARDING_COMPLETED",
        skip_serializing_if = "Option::is_none"
    )]
    pub onboarding_completed: Option<bool>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: schema::default_theme(),
            client_id: schema::SettingKey::ClientId.default_text().to_string(),
            client_secret: schema::SettingKey::ClientSecret.default_text().to_string(),
            redirect_uri: schema::SettingKey::RedirectUri.default_text().to_string(),
            notification_sound: schema::SettingKey::NotificationSound
                .default_text()
                .to_string(),
            notification_sound_only: schema::SettingKey::NotificationSoundOnly.default_bool(),
            notification_volume: schema::SettingKey::NotificationVolume.default_f64(),
            notification_timeout: schema::SettingKey::NotificationTimeout.default_f64(),
            max_title_length: schema::SettingKey::MaxTitleLength.default_usize(),
            max_content_length: schema::SettingKey::MaxContentLength.default_usize(),
            log_message_content: false,
            auto_exit_with_vr: schema::SettingKey::AutoExitWithVr.default_bool(),
            xsoverlay_recovery: schema::SettingKey::XsOverlayRecovery.default_bool(),
            xsoverlay_recovery_only_while_steamvr:
                schema::SettingKey::XsOverlayRecoveryOnlyWhileSteamVr.default_bool(),
            xsoverlay_recovery_delay_secs: schema::SettingKey::XsOverlayRecoveryDelaySecs
                .default_u32(),
            xsoverlay_recovery_max_restarts: schema::SettingKey::XsOverlayRecoveryMaxRestarts
                .default_u32(),
            overlay_mode: schema::default_overlay_mode(),
            overlay_anchor: schema::default_overlay_anchor(),
            overlay_x: schema::SettingKey::OverlayX.default_f64(),
            overlay_y: schema::SettingKey::OverlayY.default_f64(),
            overlay_z: schema::SettingKey::OverlayZ.default_f64(),
            overlay_width_m: schema::SettingKey::OverlayWidthM.default_f64(),
            overlay_scale: schema::SettingKey::OverlayScale.default_f64(),
            overlay_rotation_deg: schema::SettingKey::OverlayRotationDeg.default_f64(),
            overlay_opacity: schema::SettingKey::OverlayOpacity.default_f64(),
            overlay_distance_m: schema::SettingKey::OverlayDistanceM.default_f64(),
            whitelist_channel_ids: Vec::new(),
            receive_mode: schema::default_receive_mode(),
            bot_token: schema::SettingKey::BotToken.default_text().to_string(),
            bot_guild_id: schema::SettingKey::BotGuildId.default_text().to_string(),
            bot_user_id: schema::SettingKey::BotUserId.default_text().to_string(),
            access_token: String::new(),
            refresh_token: String::new(),
            onboarding_completed: None,
        }
    }
}

impl Config {
    /// Restore native overlay placement and appearance to their defaults.
    pub fn reset_overlay_placement(&mut self) {
        let defaults = Self::default();
        self.overlay_anchor = defaults.overlay_anchor;
        self.overlay_x = defaults.overlay_x;
        self.overlay_y = defaults.overlay_y;
        self.overlay_z = defaults.overlay_z;
        self.overlay_width_m = defaults.overlay_width_m;
        self.overlay_scale = defaults.overlay_scale;
        self.overlay_rotation_deg = defaults.overlay_rotation_deg;
        self.overlay_opacity = defaults.overlay_opacity;
        self.overlay_distance_m = defaults.overlay_distance_m;
    }

    pub(crate) fn validate_notification_timeout(&self) -> Result<(), &'static str> {
        schema::SettingKey::NotificationTimeout
            .number_spec()
            .validate(self.notification_timeout)
    }

    pub(crate) fn validate_overlay_placement(&self) -> Result<(), &'static str> {
        for key in schema::SettingKey::OVERLAY_PLACEMENT_NUMBERS {
            if let Some(value) = key.number_from_config(self) {
                key.number_spec().validate(value)?;
            }
        }
        Ok(())
    }

    pub fn needs_onboarding(&self) -> bool {
        !self
            .onboarding_completed
            .unwrap_or_else(|| self.validate().is_ok())
    }
    pub fn bot_configured(&self) -> bool {
        !self.bot_token.is_empty() && valid_id(&self.bot_guild_id) && valid_id(&self.bot_user_id)
    }
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.client_id == DEFAULT_CLIENT_ID
            || self.client_id.is_empty()
            || !self.client_id.bytes().all(|c| c.is_ascii_digit())
        {
            return Err("CLIENT_ID に Developer Portal の数字の ID を入力してください。");
        }
        if self.client_secret.trim().is_empty() || self.client_secret == DEFAULT_CLIENT_SECRET {
            return Err("CLIENT_SECRET が未設定です。");
        }
        let url = reqwest::Url::parse(&self.redirect_uri)
            .map_err(|_| "REDIRECT_URI が正しい URL ではありません。")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "REDIRECT_URI はユーザー情報・フラグメントを含まない HTTP(S) URL にしてください。",
            );
        }
        schema::SettingKey::NotificationVolume
            .number_spec()
            .validate(self.notification_volume)?;
        if self.notification_sound_only {
            schema::SOUND_ONLY_CONDITION.check_audible(
                !self.notification_sound.is_empty(),
                self.notification_volume,
            )?;
        }
        self.validate_notification_timeout()?;
        schema::SettingKey::MaxTitleLength
            .number_spec()
            .validate_usize(self.max_title_length)?;
        schema::SettingKey::MaxContentLength
            .number_spec()
            .validate_usize(self.max_content_length)?;
        schema::SettingKey::XsOverlayRecoveryDelaySecs
            .number_spec()
            .validate_u32(self.xsoverlay_recovery_delay_secs)?;
        schema::SettingKey::XsOverlayRecoveryMaxRestarts
            .number_spec()
            .validate_u32(self.xsoverlay_recovery_max_restarts)?;
        self.validate_overlay_placement()?;
        let mut unique = std::collections::HashSet::new();
        if self.whitelist_channel_ids.len() > 32
            || self
                .whitelist_channel_ids
                .iter()
                .any(|id| !valid_id(id) || !unique.insert(id))
        {
            return Err("WHITELIST_CHANNEL_IDS は重複しない数字のチャンネル ID を32件以内で指定してください。");
        }
        if !self.bot_token.is_empty()
            && (self.bot_token.len() > 512 || !self.bot_token.bytes().all(|c| c.is_ascii_graphic()))
        {
            return Err("BOT_TOKEN に空白を含まない Bot Token を入力してください。");
        }
        if (!self.bot_guild_id.is_empty()
            || self.receive_mode == crate::discord::receive::ReceiveMode::Auto)
            && !valid_id(&self.bot_guild_id)
        {
            return Err(
                "BOT_GUILD_ID に Bot と自分が参加しているサーバーの数字の ID を入力してください。",
            );
        }
        if (!self.bot_user_id.is_empty()
            || self.receive_mode == crate::discord::receive::ReceiveMode::Auto)
            && !valid_id(&self.bot_user_id)
        {
            return Err("BOT_USER_ID に自分の数字のユーザー ID を入力してください。");
        }
        if self.receive_mode == crate::discord::receive::ReceiveMode::Auto
            && self.bot_token.is_empty()
        {
            return Err("BOT_TOKEN に自動判別用 Bot の Token を入力してください。");
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('0')
        && id.len() <= 20
        && id.bytes().all(|c| c.is_ascii_digit())
        && id.parse::<u64>().is_ok()
}

pub fn get_config_path() -> PathBuf {
    if let Some(path) = CONFIG_PATH.get() {
        return path.clone();
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.join("config.json")))
        .unwrap_or_else(|| PathBuf::from("config.json"))
}

fn read_document(path: &Path) -> io::Result<Value> {
    let content = fs::read_to_string(path)?;
    let raw: Value = serde_json::from_str(content.trim_start_matches('\u{feff}')).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "JSON の形式が不正です（行 {}、列 {}）。",
                e.line(),
                e.column()
            ),
        )
    })?;
    if !raw.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "設定は JSON オブジェクトで指定してください。",
        ));
    }
    Ok(raw)
}

/// 暗号化して保存する認証情報の一覧。読込経路（検証つき・設定画面用）で共有し、項目の追加漏れを防ぐ。
fn decode_secrets(config: &mut Config) -> io::Result<()> {
    config.client_secret = storage::decode_secret(&config.client_secret)?;
    config.access_token = storage::decode_secret(&config.access_token)?;
    config.refresh_token = storage::decode_secret(&config.refresh_token)?;
    config.bot_token = storage::decode_secret(&config.bot_token)?;
    Ok(())
}

fn decode_config(raw: &Value) -> io::Result<Config> {
    let mut config: Config = serde_json::from_value(raw.clone()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "設定値の型が不正です。設定例を確認してください。",
        )
    })?;
    decode_secrets(&mut config)?;
    config
        .validate()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(config)
}

/// A check is read-only. Normal startup migrates plaintext only after validation.
pub fn load_from_path(path: &Path, protect: bool) -> io::Result<Config> {
    let _guard = if protect { Some(write_lock()?) } else { None };
    let mut raw = read_document(path)?;
    let config = decode_config(&raw)?;
    if protect && storage::needs_protection(&raw) {
        storage::protect_secrets(&mut raw)?;
        storage::atomic_write(path, &serde_json::to_vec_pretty(&raw)?)?;
        println!("🔐 認証情報を Windows ユーザーに紐づく暗号化形式で保存しました。");
    }
    Ok(config)
}

/// Setup reads existing values without migrating or overwriting the document.
pub fn setup_defaults(path: &Path) -> io::Result<Config> {
    match read_document(path) {
        Ok(raw) => {
            let mut config: Config = serde_json::from_value(raw).map_err(|_| {
                io::Error::other("設定値の型が不正です。config.json を確認してください。")
            })?;
            decode_secrets(&mut config)?;
            Ok(config)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e),
    }
}

pub fn save_setup_at(path: &Path, config: &Config) -> io::Result<()> {
    let _guard = write_lock()?;
    config.validate().map_err(io::Error::other)?;
    crate::audio::validate_local_sound_file(&config.notification_sound)
        .map_err(io::Error::other)?;
    let previous = setup_defaults(path)?;
    let mut raw = match read_document(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => serde_json::to_value(Config::default())?,
        Err(e) => return Err(e),
    };
    raw["CLIENT_ID"] = Value::String(config.client_id.clone());
    raw["CLIENT_SECRET"] = Value::String(config.client_secret.clone());
    raw["REDIRECT_URI"] = Value::String(config.redirect_uri.clone());
    raw["THEME"] = serde_json::to_value(config.theme)?;
    raw["NOTIFICATION_TIMEOUT"] = Value::from(config.notification_timeout);
    raw["NOTIFICATION_VOLUME"] = Value::from(config.notification_volume);
    raw["NOTIFICATION_SOUND"] = Value::String(config.notification_sound.clone());
    raw["NOTIFICATION_SOUND_ONLY"] = Value::Bool(config.notification_sound_only);
    raw["MAX_TITLE_LENGTH"] = Value::from(config.max_title_length);
    raw["MAX_CONTENT_LENGTH"] = Value::from(config.max_content_length);
    raw["AUTO_EXIT_WITH_VR"] = Value::Bool(config.auto_exit_with_vr);
    raw["XSOVERLAY_RECOVERY"] = Value::Bool(config.xsoverlay_recovery);
    raw["XSOVERLAY_RECOVERY_ONLY_WHILE_STEAMVR"] =
        Value::Bool(config.xsoverlay_recovery_only_while_steamvr);
    raw["XSOVERLAY_RECOVERY_DELAY_SECS"] = Value::from(config.xsoverlay_recovery_delay_secs);
    raw["XSOVERLAY_RECOVERY_MAX_RESTARTS"] = Value::from(config.xsoverlay_recovery_max_restarts);
    raw["OVERLAY_MODE"] = serde_json::to_value(config.overlay_mode)?;
    raw["OVERLAY_ANCHOR"] = serde_json::to_value(config.overlay_anchor)?;
    raw["OVERLAY_X"] = Value::from(config.overlay_x);
    raw["OVERLAY_Y"] = Value::from(config.overlay_y);
    raw["OVERLAY_Z"] = Value::from(config.overlay_z);
    raw["OVERLAY_WIDTH_M"] = Value::from(config.overlay_width_m);
    raw["OVERLAY_SCALE"] = Value::from(config.overlay_scale);
    raw["OVERLAY_ROTATION_DEG"] = Value::from(config.overlay_rotation_deg);
    raw["OVERLAY_OPACITY"] = Value::from(config.overlay_opacity);
    raw["OVERLAY_DISTANCE_M"] = Value::from(config.overlay_distance_m);
    raw["WHITELIST_CHANNEL_IDS"] = serde_json::to_value(&config.whitelist_channel_ids)?;
    raw["RECEIVE_MODE"] = serde_json::to_value(config.receive_mode)?;
    raw["BOT_TOKEN"] = Value::String(config.bot_token.clone());
    raw["BOT_GUILD_ID"] = Value::String(config.bot_guild_id.clone());
    raw["BOT_USER_ID"] = Value::String(config.bot_user_id.clone());
    if let Some(completed) = config.onboarding_completed {
        raw["ONBOARDING_COMPLETED"] = Value::Bool(completed);
    }
    if previous.client_id != config.client_id
        || previous.client_secret != config.client_secret
        || previous.redirect_uri != config.redirect_uri
    {
        raw["ACCESS_TOKEN"] = Value::String(String::new());
        raw["REFRESH_TOKEN"] = Value::String(String::new());
    }
    storage::protect_secrets(&mut raw)?;
    storage::atomic_write(path, &serde_json::to_vec_pretty(&raw)?)
}

pub fn save_tokens(access_token: &str, refresh_token: &str) -> io::Result<()> {
    save_tokens_at(&get_config_path(), access_token, refresh_token)
}

fn save_tokens_at(path: &Path, access_token: &str, refresh_token: &str) -> io::Result<()> {
    let _guard = write_lock()?;
    if access_token.is_empty() {
        return Err(io::Error::other("空のアクセストークンは保存しません。"));
    }
    // Never reset a missing/invalid document to defaults or discard unknown settings.
    let mut raw = read_document(path)?;
    decode_config(&raw)?;
    raw["ACCESS_TOKEN"] = Value::String(access_token.to_string());
    if !refresh_token.is_empty() {
        raw["REFRESH_TOKEN"] = Value::String(refresh_token.to_string());
    }
    storage::protect_secrets(&mut raw)?;
    storage::atomic_write(path, &serde_json::to_vec_pretty(&raw)?)?;
    println!("💾 認証情報を暗号化して保存しました。");
    Ok(())
}

pub fn save_receive_mode_at(
    path: &Path,
    mode: crate::discord::receive::ReceiveMode,
) -> io::Result<()> {
    let _guard = write_lock()?;
    let mut raw = read_document(path)?;
    decode_config(&raw)?;
    raw["RECEIVE_MODE"] = serde_json::to_value(mode)?;
    decode_config(&raw)?;
    storage::protect_secrets(&mut raw)?;
    storage::atomic_write(path, &serde_json::to_vec_pretty(&raw)?)
}

pub fn complete_onboarding_at(path: &Path) -> io::Result<()> {
    let _guard = write_lock()?;
    // 初回案内は設定が未作成・未入力のときに出る。ここで validate() を要求すると、案内を閉じる操作が
    // 必ず失敗する。壊れた JSON・型不正・復号できない認証情報だけを拒否し、ファイルは変更しない。
    let mut raw = match read_document(path) {
        Ok(raw) => {
            let mut config: Config = serde_json::from_value(raw.clone()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "設定値の型が不正です。設定例を確認してください。",
                )
            })?;
            decode_secrets(&mut config)?;
            raw
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
            // 認証情報のプレースホルダーを暗号化して残さないよう、完了の印だけを持つ文書から始める。
            Value::Object(Default::default())
        }
        Err(e) => return Err(e),
    };
    raw["ONBOARDING_COMPLETED"] = Value::Bool(true);
    storage::protect_secrets(&mut raw)?;
    storage::atomic_write(path, &serde_json::to_vec_pretty(&raw)?)
}

pub fn save_sound_only_at(path: &Path, enabled: bool) -> io::Result<()> {
    let _guard = write_lock()?;
    let mut raw = read_document(path)?;
    decode_config(&raw)?;
    raw["NOTIFICATION_SOUND_ONLY"] = Value::Bool(enabled);
    decode_config(&raw)?;
    storage::protect_secrets(&mut raw)?;
    storage::atomic_write(path, &serde_json::to_vec_pretty(&raw)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Sound URL tests pin their ancestor directories for the process lifetime.
    // Keep atomic config replacements below a separate parent, rather than
    // writing directly into the shared OS temp directory those tests hold.
    struct TestDirectory(PathBuf);
    impl TestDirectory {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("ditovr-config-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn onboarding_resumes_until_completed_and_preserves_existing_configuration() {
        let directory = TestDirectory::new();
        assert!(Config::default().needs_onboarding());
        let legacy = valid_config();
        assert!(!legacy.needs_onboarding());
        let path = directory.0.join(format!(
            "discord-vr-onboarding-{}.json",
            uuid::Uuid::new_v4()
        ));
        let cfg = Config {
            onboarding_completed: Some(false),
            ..legacy
        };
        save_setup_at(&path, &cfg).unwrap();
        assert!(load_from_path(&path, false).unwrap().needs_onboarding());
        save_tokens_at(&path, "dummy-access", "dummy-refresh").unwrap();
        complete_onboarding_at(&path).unwrap();
        let saved = load_from_path(&path, false).unwrap();
        assert!(!saved.needs_onboarding());
        assert_eq!(saved.access_token, "dummy-access");
        assert_eq!(saved.refresh_token, "dummy-refresh");
        assert_eq!(saved.client_secret, cfg.client_secret);
        let original = b"{broken";
        fs::write(&path, original).unwrap();
        assert!(complete_onboarding_at(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn onboarding_can_be_dismissed_before_the_app_is_configured() {
        let directory = TestDirectory::new();
        let dir = directory
            .0
            .join(format!("discord-vr-first-{}", uuid::Uuid::new_v4()));
        let path = dir.join("config.json");
        // 設定ファイルが未作成でも閉じられる。
        assert!(setup_defaults(&path).unwrap().needs_onboarding());
        complete_onboarding_at(&path).unwrap();
        assert!(!setup_defaults(&path).unwrap().needs_onboarding());
        // 認証情報が未入力（validate() に通らない）の既存ファイルでも閉じられ、他の値は保たれる。
        let unconfigured = r#"{"CLIENT_ID":"","THEME":"dark"}"#;
        fs::write(&path, unconfigured).unwrap();
        assert!(setup_defaults(&path).unwrap().needs_onboarding());
        complete_onboarding_at(&path).unwrap();
        let saved = setup_defaults(&path).unwrap();
        assert!(!saved.needs_onboarding());
        assert_eq!(saved.theme, ThemePreference::Dark);
        // 型が不正なファイル、復号できない認証情報は拒否し、内容を変えない。
        for invalid in [
            &br#"{"NOTIFICATION_TIMEOUT":"x"}"#[..],
            &br#"{"CLIENT_SECRET":"dpapi:v1:YWJj"}"#[..],
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(complete_onboarding_at(&path).is_err());
            assert_eq!(fs::read(&path).unwrap(), invalid);
        }
        // 未作成から作った設定は、認証情報のプレースホルダーを書き出さない。
        fs::remove_file(&path).unwrap();
        complete_onboarding_at(&path).unwrap();
        let created = fs::read_to_string(&path).unwrap();
        assert!(!created.contains("CLIENT_SECRET") && !created.contains("dpapi"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_protected_secret_is_decoded_by_both_load_paths() {
        let directory = TestDirectory::new();
        let path = directory
            .0
            .join(format!("discord-vr-secrets-{}.json", uuid::Uuid::new_v4()));
        let cfg = Config {
            access_token: "all-paths-access".into(),
            refresh_token: "all-paths-refresh".into(),
            bot_token: "all-paths-bot".into(),
            ..valid_config()
        };
        let mut raw = serde_json::to_value(&cfg).unwrap();
        storage::protect_secrets(&mut raw).unwrap();
        for key in [
            "CLIENT_SECRET",
            "ACCESS_TOKEN",
            "REFRESH_TOKEN",
            "BOT_TOKEN",
        ] {
            assert_ne!(
                raw[key],
                serde_json::to_value(&cfg).unwrap()[key],
                "{key} is encrypted at rest"
            );
        }
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        for loaded in [
            load_from_path(&path, false).unwrap(),
            setup_defaults(&path).unwrap(),
        ] {
            assert_eq!(loaded.client_secret, cfg.client_secret);
            assert_eq!(loaded.access_token, cfg.access_token);
            assert_eq!(loaded.refresh_token, cfg.refresh_token);
            assert_eq!(loaded.bot_token, cfg.bot_token);
        }
        fs::remove_file(path).unwrap();
    }

    fn valid_config() -> Config {
        Config {
            client_id: "123456789".into(),
            client_secret: "test-secret".into(),
            ..Config::default()
        }
    }

    #[test]
    fn legacy_json_gets_xsoverlay_and_default_placement() {
        let config = decode_config(&serde_json::json!({
            "CLIENT_ID": "123456789",
            "CLIENT_SECRET": "test-secret"
        }))
        .unwrap();
        assert_eq!(config.overlay_mode, OverlayMode::Xsoverlay);
        assert_eq!(config.overlay_anchor, OverlayAnchor::Hmd);
        assert_eq!(
            [config.overlay_x, config.overlay_y, config.overlay_z],
            [0.0; 3]
        );
        assert_eq!(config.overlay_width_m, 0.6);
        assert_eq!(config.overlay_scale, 1.0);
        assert_eq!(config.overlay_rotation_deg, 0.0);
        assert_eq!(config.overlay_opacity, 1.0);
        assert_eq!(config.overlay_distance_m, 1.0);
    }

    #[test]
    fn overlay_settings_validate_bounds_and_finiteness() {
        type SetOverlayField = fn(&mut Config, f64);
        let fields: [(SetOverlayField, f64, f64); 8] = [
            (|c, v| c.overlay_x = v, -2.0, 2.0),
            (|c, v| c.overlay_y = v, -2.0, 2.0),
            (|c, v| c.overlay_z = v, -2.0, 2.0),
            (|c, v| c.overlay_width_m = v, 0.1, 1.0),
            (|c, v| c.overlay_scale = v, 0.5, 2.0),
            (|c, v| c.overlay_rotation_deg = v, -180.0, 180.0),
            (|c, v| c.overlay_opacity = v, 0.1, 1.0),
            (|c, v| c.overlay_distance_m = v, 0.5, 3.0),
        ];
        for (set, min, max) in fields {
            let mut config = valid_config();
            for valid in [min, max] {
                set(&mut config, valid);
                assert!(config.validate().is_ok());
            }
            for invalid in [
                min - 0.001,
                max + 0.001,
                f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ] {
                set(&mut config, invalid);
                assert!(config.validate().is_err());
            }
        }
    }

    #[test]
    fn overlay_json_rejects_invalid_values() {
        for (key, value) in [
            ("OVERLAY_MODE", serde_json::json!("custom")),
            ("OVERLAY_ANCHOR", serde_json::json!("controller")),
            ("OVERLAY_X", serde_json::json!(-2.01)),
            ("OVERLAY_WIDTH_M", serde_json::json!("NaN")),
            ("OVERLAY_OPACITY", Value::Null),
        ] {
            let mut raw = serde_json::to_value(valid_config()).unwrap();
            raw[key] = value;
            assert!(decode_config(&raw).is_err(), "{key}");
        }
    }

    #[test]
    fn overlay_settings_round_trip_and_reset_placement() {
        let directory = TestDirectory::new();
        let path = directory
            .0
            .join(format!("ditovr-overlay-{}.json", uuid::Uuid::new_v4()));
        let mut raw = serde_json::to_value(valid_config()).unwrap();
        raw["EXTENSION"] = serde_json::json!({"enabled": true});
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let mut config = Config {
            overlay_mode: OverlayMode::Native,
            overlay_anchor: OverlayAnchor::Right,
            overlay_x: -0.2,
            overlay_y: 0.3,
            overlay_z: 0.4,
            overlay_width_m: 0.5,
            overlay_scale: 1.5,
            overlay_rotation_deg: -90.0,
            overlay_opacity: 0.75,
            overlay_distance_m: 2.0,
            ..valid_config()
        };
        save_setup_at(&path, &config).unwrap();
        let saved = read_document(&path).unwrap();
        assert_eq!(saved["OVERLAY_MODE"], "native");
        assert_eq!(saved["OVERLAY_ANCHOR"], "right");
        assert_eq!(saved["EXTENSION"], raw["EXTENSION"]);
        assert!(saved.get("OVERLAY_ASPECT").is_none());
        assert!(load_from_path(&path, false).unwrap() == config);
        config.overlay_distance_m = f64::NAN;
        assert!(save_setup_at(&path, &config).is_err());
        assert_eq!(read_document(&path).unwrap(), saved);
        config.reset_overlay_placement();
        assert!(
            config
                == Config {
                    overlay_mode: OverlayMode::Native,
                    ..valid_config()
                }
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn migration_preserves_tokens_and_extensions_without_overwriting() {
        let directory = TestDirectory::new();
        let directory = directory
            .0
            .join(format!("discord-vr-migrate-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let previous = directory.join("old.json");
        let destination = directory.join("new.json");
        let cfg = Config {
            access_token: "migration-access".into(),
            refresh_token: "migration-refresh".into(),
            ..valid_config()
        };
        let mut raw = serde_json::to_value(&cfg).unwrap();
        raw["PRIVACY_MODE"] = Value::Bool(true);
        raw["CUSTOM_EXTENSION"] = serde_json::json!({"enabled": true});
        let original = serde_json::to_vec(&raw).unwrap();
        fs::write(&previous, &original).unwrap();
        assert!(migrate_config_at(&previous, &destination).unwrap());
        assert_eq!(fs::read(&previous).unwrap(), original);
        let migrated = load_from_path(&destination, false).unwrap();
        assert_eq!(migrated.client_secret, cfg.client_secret);
        assert_eq!(migrated.access_token, cfg.access_token);
        assert_eq!(migrated.refresh_token, cfg.refresh_token);
        assert_eq!(read_document(&destination).unwrap()["PRIVACY_MODE"], true);
        let document = read_document(&destination).unwrap();
        assert_eq!(document["CUSTOM_EXTENSION"], raw["CUSTOM_EXTENSION"]);
        assert!(!storage::needs_protection(&document));
        let saved = fs::read(&destination).unwrap();
        fs::write(&previous, b"{broken").unwrap();
        assert!(!migrate_config_at(&previous, &destination).unwrap());
        assert_eq!(fs::read(&destination).unwrap(), saved);
        fs::remove_file(&destination).unwrap();
        assert!(migrate_config_at(&previous, &destination).is_err());
        assert!(!destination.exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn mode_changes_survive_token_refresh_and_reject_broken_settings() {
        let directory = TestDirectory::new();
        let path = directory
            .0
            .join(format!("discord-vr-mode-{}.json", uuid::Uuid::new_v4()));
        let cfg = Config {
            notification_sound: "default".into(),
            notification_volume: 0.6,
            ..valid_config()
        };
        save_setup_at(&path, &cfg).unwrap();
        let mut raw = read_document(&path).unwrap();
        raw["EXTRA_SETTING"] = Value::from("keep");
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let token_path = path.clone();
        let tokens = std::thread::spawn(move || {
            for _ in 0..20 {
                save_tokens_at(&token_path, "new-access", "new-refresh").unwrap();
            }
        });
        for _ in 0..20 {
            save_sound_only_at(&path, false).unwrap();
            save_sound_only_at(&path, true).unwrap();
        }
        tokens.join().unwrap();
        let saved = load_from_path(&path, false).unwrap();
        assert!(saved.notification_sound_only);
        assert_eq!(saved.access_token, "new-access");
        assert_eq!(saved.refresh_token, "new-refresh");
        assert_eq!(read_document(&path).unwrap()["EXTRA_SETTING"], "keep");
        assert!(!storage::needs_protection(&read_document(&path).unwrap()));
        fs::write(&path, b"{broken").unwrap();
        assert!(save_sound_only_at(&path, false).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{broken");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn bot_token_and_receive_mode_round_trip_without_losing_oauth_credentials() {
        let directory = TestDirectory::new();
        use crate::discord::receive::ReceiveMode;
        let mut cfg = valid_config();
        cfg.bot_token = "dummy-bot-token".into();
        cfg.bot_guild_id = "300".into();
        cfg.bot_user_id = "200".into();
        let path = directory
            .0
            .join(format!("discord-vr-bot-{}.json", uuid::Uuid::new_v4()));
        save_setup_at(&path, &cfg).unwrap();
        assert!(!fs::read_to_string(&path)
            .unwrap()
            .contains("dummy-bot-token"));
        save_tokens_at(&path, "dummy-access", "dummy-refresh").unwrap();
        save_receive_mode_at(&path, ReceiveMode::Auto).unwrap();
        let saved = load_from_path(&path, false).unwrap();
        assert_eq!(saved.receive_mode, ReceiveMode::Auto);
        assert_eq!(saved.bot_token, cfg.bot_token);
        assert_eq!(saved.access_token, "dummy-access");
        assert_eq!(saved.refresh_token, "dummy-refresh");
        cfg.bot_token.clear();
        cfg.receive_mode = ReceiveMode::Auto;
        assert!(cfg.validate().is_err());
        cfg.receive_mode = ReceiveMode::Normal;
        save_setup_at(&path, &cfg).unwrap();
        assert!(!load_from_path(&path, false).unwrap().bot_configured());
        assert!(save_receive_mode_at(&path, ReceiveMode::Auto).is_err());
        assert_eq!(
            load_from_path(&path, false).unwrap().receive_mode,
            ReceiveMode::Normal
        );
        let mut raw = read_document(&path).unwrap();
        raw["RECEIVE_MODE"] = Value::String("broken".into());
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(save_receive_mode_at(&path, ReceiveMode::Normal).is_err());
        assert_eq!(read_document(&path).unwrap()["RECEIVE_MODE"], "broken");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn whitelist_validates_ids_and_survives_secret_and_mode_updates() {
        let directory = TestDirectory::new();
        let mut cfg = valid_config();
        cfg.whitelist_channel_ids = vec!["123456789012345678".into(), "234567890123456789".into()];
        let path = directory.0.join(format!(
            "discord-vr-whitelist-{}.json",
            uuid::Uuid::new_v4()
        ));
        save_setup_at(&path, &cfg).unwrap();
        save_tokens_at(&path, "dummy-access", "dummy-refresh").unwrap();
        save_sound_only_at(&path, false).unwrap();
        assert_eq!(
            load_from_path(&path, false).unwrap().whitelist_channel_ids,
            cfg.whitelist_channel_ids
        );
        for invalid in [
            vec![""],
            vec!["0"],
            vec!["abc"],
            vec!["18446744073709551616"],
            vec!["123", "123"],
        ] {
            cfg.whitelist_channel_ids = invalid.into_iter().map(str::to_string).collect();
            assert!(cfg.validate().is_err());
        }
        cfg.whitelist_channel_ids = (1..=33).map(|id| id.to_string()).collect();
        assert!(cfg.validate().is_err());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn invalid_values_are_rejected() {
        let mut config = valid_config();
        assert!(config.validate().is_ok());
        config.notification_volume = 1.1;
        assert!(config.validate().is_err());
        config.notification_volume = 0.0;
        config.notification_timeout = f64::NAN;
        assert!(config.validate().is_err());
        config.notification_timeout = 5.0;
        config.max_content_length = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn legacy_config_gets_safe_defaults() {
        let config = decode_config(&serde_json::json!({
            "CLIENT_ID": "123456789", "CLIENT_SECRET": "test-secret",
            "REDIRECT_URI": "http://localhost/"
        }))
        .unwrap();
        assert!(!config.notification_sound_only);
        assert!(!config.log_message_content);
        assert_eq!(config.notification_volume, 0.0);
        assert_eq!(config.theme, ThemePreference::System);
        assert!(!config.xsoverlay_recovery);
        assert!(config.xsoverlay_recovery_only_while_steamvr);
        assert_eq!(config.xsoverlay_recovery_delay_secs, 10);
        assert_eq!(config.xsoverlay_recovery_max_restarts, 3);
    }

    #[test]
    fn recovery_limits_are_validated_at_both_ends() {
        let mut config = valid_config();
        for delay in [4, 5, 120, 121] {
            config.xsoverlay_recovery_delay_secs = delay;
            assert_eq!(config.validate().is_ok(), (5..=120).contains(&delay));
        }
        config.xsoverlay_recovery_delay_secs = 10;
        for restarts in [0, 1, 10, 11] {
            config.xsoverlay_recovery_max_restarts = restarts;
            assert_eq!(config.validate().is_ok(), (1..=10).contains(&restarts));
        }
    }

    #[test]
    fn recovery_settings_round_trip_and_preserve_unknown_keys_and_tokens() {
        let directory = TestDirectory::new();
        let path = directory
            .0
            .join(format!("ditovr-recovery-{}.json", uuid::Uuid::new_v4()));
        let mut raw = serde_json::json!({
            "CLIENT_ID": "123456789",
            "CLIENT_SECRET": "test-secret",
            "ACCESS_TOKEN": "dummy-access",
            "REFRESH_TOKEN": "dummy-refresh",
            "EXTENSION": {"future": [1, true]},
        });
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let mut config = load_from_path(&path, false).unwrap();
        config.xsoverlay_recovery = true;
        config.xsoverlay_recovery_only_while_steamvr = false;
        config.xsoverlay_recovery_delay_secs = 120;
        config.xsoverlay_recovery_max_restarts = 10;
        save_setup_at(&path, &config).unwrap();
        assert_eq!(read_document(&path).unwrap()["EXTENSION"], raw["EXTENSION"]);
        assert!(!storage::needs_protection(&read_document(&path).unwrap()));
        assert!(load_from_path(&path, false).unwrap() == config);
        config.xsoverlay_recovery_max_restarts = 0;
        assert!(save_setup_at(&path, &config).is_err());
        assert_eq!(
            load_from_path(&path, false)
                .unwrap()
                .xsoverlay_recovery_max_restarts,
            10
        );
        fs::remove_file(path).unwrap();
        raw["XSOVERLAY_RECOVERY_DELAY_SECS"] = Value::String("10".into());
        assert!(decode_config(&raw).is_err());
    }

    #[test]
    fn sound_only_persists_without_losing_tokens_or_extensions_and_rejects_mute() {
        let directory = TestDirectory::new();
        let path = directory
            .0
            .join(format!("ditovr-sound-mode-{}.json", uuid::Uuid::new_v4()));
        let mut cfg = valid_config();
        save_setup_at(&path, &cfg).unwrap();
        let unchanged = fs::read(&path).unwrap();
        assert!(save_sound_only_at(&path, true).is_err());
        assert_eq!(fs::read(&path).unwrap(), unchanged);
        cfg.notification_sound = "default".into();
        cfg.notification_volume = 0.6;
        save_setup_at(&path, &cfg).unwrap();
        save_tokens_at(&path, "dummy-access", "dummy-refresh").unwrap();
        let mut raw = read_document(&path).unwrap();
        raw["EXTRA_SETTING"] = serde_json::json!({"keep": true});
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        save_sound_only_at(&path, true).unwrap();
        save_tokens_at(&path, "new-access", "new-refresh").unwrap();
        let saved = load_from_path(&path, false).unwrap();
        assert!(saved.notification_sound_only);
        assert_eq!(saved.notification_sound, "default");
        assert_eq!(saved.notification_volume, 0.6);
        assert_eq!(saved.access_token, "new-access");
        assert_eq!(saved.refresh_token, "new-refresh");
        assert_eq!(saved.client_secret, cfg.client_secret);
        let raw = read_document(&path).unwrap();
        assert_eq!(raw["EXTRA_SETTING"], serde_json::json!({"keep": true}));
        assert!(!storage::needs_protection(&raw));
        save_sound_only_at(&path, false).unwrap();
        assert!(
            !load_from_path(&path, false)
                .unwrap()
                .notification_sound_only
        );
        for sound in ["", "default"] {
            cfg.notification_sound = sound.into();
            cfg.notification_volume = 0.0;
            cfg.notification_sound_only = true;
            assert!(cfg
                .validate()
                .unwrap_err()
                .starts_with("NOTIFICATION_SOUND_ONLY"));
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn theme_survives_save_and_other_settings_updates() {
        let directory = TestDirectory::new();
        let path = directory
            .0
            .join(format!("discord-vr-theme-{}.json", uuid::Uuid::new_v4()));
        let mut config = valid_config();
        for theme in [
            ThemePreference::Dark,
            ThemePreference::Light,
            ThemePreference::System,
        ] {
            config.theme = theme;
            save_setup_at(&path, &config).unwrap();
            save_tokens_at(&path, "dummy-access", "dummy-refresh").unwrap();
            save_sound_only_at(&path, false).unwrap();
            assert_eq!(load_from_path(&path, false).unwrap().theme, theme);
        }
        fs::remove_file(path).unwrap();
        assert!(serde_json::from_value::<Config>(serde_json::json!({"THEME":"unknown"})).is_err());
    }

    #[test]
    fn token_save_preserves_settings_and_invalid_file() {
        let directory = TestDirectory::new();
        let dir = directory
            .0
            .join(format!("discord-vr-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        let mut raw = serde_json::to_value(valid_config()).unwrap();
        raw["EXTRA_SETTING"] = serde_json::json!({"keep": true});
        raw["REFRESH_TOKEN"] = Value::String("old-refresh".into());
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        save_tokens_at(&path, "new-access", "").unwrap();
        let saved = read_document(&path).unwrap();
        assert_eq!(saved["EXTRA_SETTING"], raw["EXTRA_SETTING"]);
        assert!(!storage::needs_protection(&saved));
        let config = load_from_path(&path, false).unwrap();
        assert_eq!(config.access_token, "new-access");
        assert_eq!(config.refresh_token, "old-refresh");
        fs::write(&path, b"{broken").unwrap();
        assert!(save_tokens_at(&path, "new-access", "").is_err());
        assert_eq!(fs::read(&path).unwrap().as_slice(), b"{broken");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn readonly_check_does_not_migrate_plaintext() {
        let directory = TestDirectory::new();
        let path = directory
            .0
            .join(format!("discord-vr-{}.json", uuid::Uuid::new_v4()));
        let bytes = serde_json::to_vec(&valid_config()).unwrap();
        fs::write(&path, &bytes).unwrap();
        load_from_path(&path, false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        load_from_path(&path, true).unwrap();
        assert!(!storage::needs_protection(&read_document(&path).unwrap()));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn setup_encrypts_immediately_preserves_settings_and_resets_foreign_tokens() {
        let directory = TestDirectory::new();
        let path = directory
            .0
            .join(format!("discord-vr-setup-{}.json", uuid::Uuid::new_v4()));
        let config = valid_config();
        save_setup_at(&path, &config).unwrap();
        assert!(!storage::needs_protection(&read_document(&path).unwrap()));
        save_tokens_at(&path, "old-access", "old-refresh").unwrap();
        let mut raw = read_document(&path).unwrap();
        raw["EXTRA_SETTING"] = serde_json::json!({ "keep": true });
        raw["NOTIFICATION_TIMEOUT"] = Value::from(12.0);
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let mut edited = setup_defaults(&path).unwrap();
        edited.notification_sound_only = true;
        edited.notification_sound = "default".into();
        edited.notification_volume = 0.6;
        save_setup_at(&path, &edited).unwrap();
        assert_eq!(
            load_from_path(&path, false).unwrap().access_token,
            "old-access"
        );
        edited.client_id = "987654321".into();
        save_setup_at(&path, &edited).unwrap();
        let loaded = load_from_path(&path, false).unwrap();
        assert!(loaded.access_token.is_empty());
        assert!(loaded.refresh_token.is_empty());
        assert!(loaded.notification_sound_only);
        assert_eq!(loaded.notification_timeout, 12.0);
        assert_eq!(
            read_document(&path).unwrap()["EXTRA_SETTING"],
            raw["EXTRA_SETTING"]
        );
        fs::write(&path, b"{broken").unwrap();
        assert!(save_setup_at(&path, &edited).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{broken");
        fs::remove_file(path).unwrap();
    }
}

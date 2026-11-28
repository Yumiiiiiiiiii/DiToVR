//! Pure Core page model for the SteamVR Dashboard settings screen (no rendering).
//!
//! All value validation delegates to [`Config`] and [`super::overlay_placement`].
//! All side effects are emitted as [`SettingsCommand`] values for the host's
//! existing `Runtime::execute` command path.

use super::{
    overlay_placement::{overlay_placement, OverlayPlacement},
    overlay_render,
    supervisor::{RecoveryState, RecoveryStatus},
    DashboardEvent, DashboardEventSource, OpenVrOverlay, XsOverlaySender,
};
use crate::config::{schema, Config, OverlayAnchor, OverlayMode};

/// OpenVR primary (left) pointer button mask used by `DashboardEvent::Down` / `Up`.
pub const PRIMARY_MOUSE_BUTTON: u32 = 1;
pub const TEST_NOTIFICATION_TITLE: &str = "DiToVR";
pub const TEST_NOTIFICATION_BODY: &str = "これはテスト通知です";
pub const PREVIEW_NOTIFICATION_TITLE: &str = "DiToVR";
pub const PREVIEW_NOTIFICATION_BODY: &str = "オーバーレイ表示位置のプレビュー";

const NON_STEPPABLE_ITEM: &str = "この項目は増減できません。決定操作を実行してください。";
const NON_NUMERIC_ITEM: &str = "この項目には数値を直接設定できません。";

/// Category tabs on the VR settings page aligned with the Desktop tabs and Core schema groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SettingsTab {
    #[default]
    Notification,
    Overlay,
    Behavior,
}

impl SettingsTab {
    pub const ALL: [Self; 3] = [Self::Notification, Self::Overlay, Self::Behavior];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Notification => "通知",
            Self::Overlay => "オーバーレイ",
            Self::Behavior => "動作設定",
        }
    }

    /// Core schema groups hosted by this VR tab, in canonical display order.
    pub const fn groups(self) -> &'static [schema::SettingGroup] {
        match self {
            Self::Notification => &[
                schema::SettingGroup::Notification,
                schema::SettingGroup::SoundAndDisplay,
            ],
            Self::Overlay => &[schema::SettingGroup::Overlay],
            Self::Behavior => &[schema::SettingGroup::RecoveryAndStartup],
        }
    }

    /// Map a Core schema group to the VR tab that displays its VR-editable items.
    pub const fn from_group(group: schema::SettingGroup) -> Option<Self> {
        match group {
            schema::SettingGroup::Notification | schema::SettingGroup::SoundAndDisplay => {
                Some(Self::Notification)
            }
            schema::SettingGroup::Overlay => Some(Self::Overlay),
            schema::SettingGroup::RecoveryAndStartup => Some(Self::Behavior),
            schema::SettingGroup::Connection => None,
        }
    }
}

/// Every controllable item on the VR settings page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingId {
    OverlayMode,
    OverlayAnchor,
    OverlayX,
    OverlayY,
    OverlayZ,
    OverlayDistance,
    OverlayWidth,
    OverlayScale,
    OverlayRotation,
    OverlayOpacity,
    PreviewOverlay,
    NotificationSoundOnly,
    NotificationVolume,
    NotificationTimeout,
    MaxTitleLength,
    MaxContentLength,
    TestNotification,
    ResetDefaults,
    RecoveryEnabled,
    RecoveryOnlyWhileSteamVr,
    RecoveryDelaySecs,
    RecoveryMaxRestarts,
    RecoveryPauseToggle,
    RecoveryRestart,
    AutoExitWithVr,
}

/// Control interaction category for each setting item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingKind {
    Toggle,
    Choice,
    Stepper,
    Action,
}

/// Static definition of a VR settings page item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingSpec {
    pub id: SettingId,
    pub label: &'static str,
    pub description: &'static str,
    pub kind: SettingKind,
    pub step: Option<f64>,
    pub unit: &'static str,
}

impl SettingId {
    /// Complete ordered list of VR settings page items, grouped to match Desktop and Core schema.
    pub const ALL: [Self; 25] = [
        // Tab 1: 通知 (Notification + SoundAndDisplay + actions)
        Self::NotificationSoundOnly,
        Self::NotificationTimeout,
        Self::NotificationVolume,
        Self::MaxTitleLength,
        Self::MaxContentLength,
        Self::TestNotification,
        Self::ResetDefaults,
        // Tab 2: オーバーレイ (Overlay)
        Self::OverlayMode,
        Self::PreviewOverlay,
        Self::OverlayAnchor,
        Self::OverlayX,
        Self::OverlayY,
        Self::OverlayZ,
        Self::OverlayDistance,
        Self::OverlayWidth,
        Self::OverlayScale,
        Self::OverlayRotation,
        Self::OverlayOpacity,
        // Tab 3: 動作設定 (RecoveryAndStartup settings + recovery actions)
        Self::RecoveryEnabled,
        Self::RecoveryOnlyWhileSteamVr,
        Self::RecoveryDelaySecs,
        Self::RecoveryMaxRestarts,
        Self::AutoExitWithVr,
        Self::RecoveryPauseToggle,
        Self::RecoveryRestart,
    ];

    /// Core schema group owning this item, or `None` for page-level utility actions.
    pub const fn group(self) -> Option<schema::SettingGroup> {
        if let Some(key) = self.schema_key() {
            return key.group();
        }
        match self {
            Self::RecoveryPauseToggle | Self::RecoveryRestart => {
                Some(schema::SettingGroup::RecoveryAndStartup)
            }
            Self::PreviewOverlay => Some(schema::SettingGroup::Overlay),
            Self::TestNotification | Self::ResetDefaults => None,
            _ => unreachable!(),
        }
    }

    /// Section heading label rendered above this item on the VR settings page.
    pub const fn section_label(self) -> &'static str {
        match self {
            Self::RecoveryPauseToggle | Self::RecoveryRestart => "自動復旧の操作",
            _ => match self.group() {
                Some(group) => group.label(),
                None => "操作",
            },
        }
    }

    /// Category tab containing this item (derived from the Core schema group).
    pub const fn tab(self) -> SettingsTab {
        match self.group() {
            Some(group) => match SettingsTab::from_group(group) {
                Some(tab) => tab,
                None => SettingsTab::Behavior,
            },
            None => SettingsTab::Notification,
        }
    }

    /// Unified Core schema key corresponding to this VR settings page item, if any.
    pub const fn schema_key(self) -> Option<schema::SettingKey> {
        match self {
            Self::OverlayMode => Some(schema::SettingKey::OverlayMode),
            Self::OverlayAnchor => Some(schema::SettingKey::OverlayAnchor),
            Self::OverlayX => Some(schema::SettingKey::OverlayX),
            Self::OverlayY => Some(schema::SettingKey::OverlayY),
            Self::OverlayZ => Some(schema::SettingKey::OverlayZ),
            Self::OverlayDistance => Some(schema::SettingKey::OverlayDistanceM),
            Self::OverlayWidth => Some(schema::SettingKey::OverlayWidthM),
            Self::OverlayScale => Some(schema::SettingKey::OverlayScale),
            Self::OverlayRotation => Some(schema::SettingKey::OverlayRotationDeg),
            Self::OverlayOpacity => Some(schema::SettingKey::OverlayOpacity),
            Self::NotificationSoundOnly => Some(schema::SettingKey::NotificationSoundOnly),
            Self::NotificationVolume => Some(schema::SettingKey::NotificationVolume),
            Self::NotificationTimeout => Some(schema::SettingKey::NotificationTimeout),
            Self::MaxTitleLength => Some(schema::SettingKey::MaxTitleLength),
            Self::MaxContentLength => Some(schema::SettingKey::MaxContentLength),
            Self::RecoveryEnabled => Some(schema::SettingKey::XsOverlayRecovery),
            Self::RecoveryOnlyWhileSteamVr => {
                Some(schema::SettingKey::XsOverlayRecoveryOnlyWhileSteamVr)
            }
            Self::RecoveryDelaySecs => Some(schema::SettingKey::XsOverlayRecoveryDelaySecs),
            Self::RecoveryMaxRestarts => Some(schema::SettingKey::XsOverlayRecoveryMaxRestarts),
            Self::AutoExitWithVr => Some(schema::SettingKey::AutoExitWithVr),
            Self::RecoveryPauseToggle
            | Self::RecoveryRestart
            | Self::PreviewOverlay
            | Self::TestNotification
            | Self::ResetDefaults => None,
        }
    }

    pub const fn spec(self) -> SettingSpec {
        if let Some(key) = self.schema_key() {
            let s = schema::spec(key);
            let (kind, step, unit) = match s.kind {
                schema::ValueKind::Bool => (SettingKind::Toggle, None, ""),
                schema::ValueKind::Choice(_) => (SettingKind::Choice, None, ""),
                schema::ValueKind::Number(n) => (SettingKind::Stepper, Some(n.step), n.unit),
                schema::ValueKind::Text
                | schema::ValueKind::Secret
                | schema::ValueKind::StringList
                | schema::ValueKind::FileOrPreset => (SettingKind::Action, None, ""),
            };
            return SettingSpec {
                id: self,
                label: s.label,
                description: s.description,
                kind,
                step,
                unit,
            };
        }
        match self {
            Self::PreviewOverlay => SettingSpec {
                id: self,
                label: "配置プレビュー",
                description: "保存済みの配置で独自オーバーレイの位置を確認します。",
                kind: SettingKind::Action,
                step: None,
                unit: "",
            },
            Self::RecoveryPauseToggle => SettingSpec {
                id: self,
                label: "自動復旧の一時停止",
                description: "XSOverlay の自動復旧を一時停止または再開します。",
                kind: SettingKind::Action,
                step: None,
                unit: "",
            },
            Self::RecoveryRestart => SettingSpec {
                id: self,
                label: "XSOverlay 手動再起動",
                description: "XSOverlay を手動で再起動します。",
                kind: SettingKind::Action,
                step: None,
                unit: "",
            },
            Self::TestNotification => SettingSpec {
                id: self,
                label: "テスト通知",
                description: "現在の設定で VR 内にテスト通知を送信します。",
                kind: SettingKind::Action,
                step: None,
                unit: "",
            },
            Self::ResetDefaults => SettingSpec {
                id: self,
                label: "デフォルトに戻す",
                description: "配置・通知・自動復旧の設定を既定値に戻します。",
                kind: SettingKind::Action,
                step: None,
                unit: "",
            },
            Self::OverlayMode
            | Self::OverlayAnchor
            | Self::OverlayX
            | Self::OverlayY
            | Self::OverlayZ
            | Self::OverlayDistance
            | Self::OverlayWidth
            | Self::OverlayScale
            | Self::OverlayRotation
            | Self::OverlayOpacity
            | Self::NotificationSoundOnly
            | Self::NotificationVolume
            | Self::NotificationTimeout
            | Self::MaxTitleLength
            | Self::MaxContentLength
            | Self::RecoveryEnabled
            | Self::RecoveryOnlyWhileSteamVr
            | Self::RecoveryDelaySecs
            | Self::RecoveryMaxRestarts
            | Self::AutoExitWithVr => unreachable!(),
        }
    }
}

/// Current display value of a setting item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SettingValue {
    Bool(bool),
    OverlayMode(OverlayMode),
    OverlayAnchor(OverlayAnchor),
    Number(f64),
    Action,
}

/// Non-secret VR configuration subset managed by the Dashboard settings page.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsValues {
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
    pub notification_sound_only: bool,
    pub notification_volume: f64,
    pub notification_timeout: f64,
    pub max_title_length: usize,
    pub max_content_length: usize,
    pub xsoverlay_recovery: bool,
    pub xsoverlay_recovery_only_while_steamvr: bool,
    pub xsoverlay_recovery_delay_secs: u32,
    pub xsoverlay_recovery_max_restarts: u32,
    pub auto_exit_with_vr: bool,
    /// Read-only host metadata: whether a notification sound preset or file is configured on PC.
    pub notification_sound_configured: bool,
}

impl Default for SettingsValues {
    fn default() -> Self {
        Self::defaults()
    }
}

impl SettingsValues {
    pub fn from_config(config: &Config) -> Self {
        Self {
            overlay_mode: config.overlay_mode,
            overlay_anchor: config.overlay_anchor,
            overlay_x: config.overlay_x,
            overlay_y: config.overlay_y,
            overlay_z: config.overlay_z,
            overlay_width_m: config.overlay_width_m,
            overlay_scale: config.overlay_scale,
            overlay_rotation_deg: config.overlay_rotation_deg,
            overlay_opacity: config.overlay_opacity,
            overlay_distance_m: config.overlay_distance_m,
            notification_sound_only: config.notification_sound_only,
            notification_volume: config.notification_volume,
            notification_timeout: config.notification_timeout,
            max_title_length: config.max_title_length,
            max_content_length: config.max_content_length,
            xsoverlay_recovery: config.xsoverlay_recovery,
            xsoverlay_recovery_only_while_steamvr: config.xsoverlay_recovery_only_while_steamvr,
            xsoverlay_recovery_delay_secs: config.xsoverlay_recovery_delay_secs,
            xsoverlay_recovery_max_restarts: config.xsoverlay_recovery_max_restarts,
            auto_exit_with_vr: config.auto_exit_with_vr,
            notification_sound_configured: !config.notification_sound.is_empty(),
        }
    }

    /// Restore all VR page settings to their Core defaults using `Config::reset_overlay_placement`.
    pub fn defaults() -> Self {
        let mut config = Config::default();
        config.reset_overlay_placement();
        Self::from_config(&config)
    }

    pub fn apply_to_config(&self, config: &mut Config) {
        config.overlay_mode = self.overlay_mode;
        config.overlay_anchor = self.overlay_anchor;
        config.overlay_x = self.overlay_x;
        config.overlay_y = self.overlay_y;
        config.overlay_z = self.overlay_z;
        config.overlay_width_m = self.overlay_width_m;
        config.overlay_scale = self.overlay_scale;
        config.overlay_rotation_deg = self.overlay_rotation_deg;
        config.overlay_opacity = self.overlay_opacity;
        config.overlay_distance_m = self.overlay_distance_m;
        config.notification_sound_only = self.notification_sound_only;
        config.notification_volume = self.notification_volume;
        config.notification_timeout = self.notification_timeout;
        config.max_title_length = self.max_title_length;
        config.max_content_length = self.max_content_length;
        config.xsoverlay_recovery = self.xsoverlay_recovery;
        config.xsoverlay_recovery_only_while_steamvr = self.xsoverlay_recovery_only_while_steamvr;
        config.xsoverlay_recovery_delay_secs = self.xsoverlay_recovery_delay_secs;
        config.xsoverlay_recovery_max_restarts = self.xsoverlay_recovery_max_restarts;
        config.auto_exit_with_vr = self.auto_exit_with_vr;
    }

    /// Validate using the unified Core schema and `overlay_placement` validators.
    pub fn validate(&self) -> Result<(), &'static str> {
        let mut candidate = Config::default();
        self.apply_to_config(&mut candidate);
        schema::SettingKey::NotificationVolume
            .number_spec()
            .validate(self.notification_volume)?;
        if self.notification_sound_only {
            schema::SOUND_ONLY_CONDITION
                .check_audible(self.notification_sound_configured, self.notification_volume)?;
        }
        candidate.validate_notification_timeout()?;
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
        overlay_placement(&candidate, Some(0), Some(0))?;
        Ok(())
    }

    pub fn native_overlay_enabled(&self) -> bool {
        matches!(self.overlay_mode, OverlayMode::Auto | OverlayMode::Native)
    }
}

/// Partial settings update emitted for `Runtime::execute("save", ...)`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsPatch {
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
    pub notification_sound_only: Option<bool>,
    pub notification_volume: Option<f64>,
    pub notification_timeout: Option<f64>,
    pub max_title_length: Option<usize>,
    pub max_content_length: Option<usize>,
    pub xsoverlay_recovery: Option<bool>,
    pub xsoverlay_recovery_only_while_steamvr: Option<bool>,
    pub xsoverlay_recovery_delay_secs: Option<u32>,
    pub xsoverlay_recovery_max_restarts: Option<u32>,
    pub auto_exit_with_vr: Option<bool>,
}

impl SettingsPatch {
    /// Preserve earlier explicit edits while an acknowledgement is outstanding.
    pub fn overlay(&mut self, newer: &Self) {
        self.overlay_mode = newer.overlay_mode.or(self.overlay_mode);
        self.overlay_anchor = newer.overlay_anchor.or(self.overlay_anchor);
        self.overlay_x = newer.overlay_x.or(self.overlay_x);
        self.overlay_y = newer.overlay_y.or(self.overlay_y);
        self.overlay_z = newer.overlay_z.or(self.overlay_z);
        self.overlay_width_m = newer.overlay_width_m.or(self.overlay_width_m);
        self.overlay_scale = newer.overlay_scale.or(self.overlay_scale);
        self.overlay_rotation_deg = newer.overlay_rotation_deg.or(self.overlay_rotation_deg);
        self.overlay_opacity = newer.overlay_opacity.or(self.overlay_opacity);
        self.overlay_distance_m = newer.overlay_distance_m.or(self.overlay_distance_m);
        self.notification_sound_only = newer
            .notification_sound_only
            .or(self.notification_sound_only);
        self.notification_volume = newer.notification_volume.or(self.notification_volume);
        self.notification_timeout = newer.notification_timeout.or(self.notification_timeout);
        self.max_title_length = newer.max_title_length.or(self.max_title_length);
        self.max_content_length = newer.max_content_length.or(self.max_content_length);
        self.xsoverlay_recovery = newer.xsoverlay_recovery.or(self.xsoverlay_recovery);
        self.xsoverlay_recovery_only_while_steamvr = newer
            .xsoverlay_recovery_only_while_steamvr
            .or(self.xsoverlay_recovery_only_while_steamvr);
        self.xsoverlay_recovery_delay_secs = newer
            .xsoverlay_recovery_delay_secs
            .or(self.xsoverlay_recovery_delay_secs);
        self.xsoverlay_recovery_max_restarts = newer
            .xsoverlay_recovery_max_restarts
            .or(self.xsoverlay_recovery_max_restarts);
        self.auto_exit_with_vr = newer.auto_exit_with_vr.or(self.auto_exit_with_vr);
    }

    pub fn from_values(values: &SettingsValues) -> Self {
        Self {
            overlay_mode: Some(values.overlay_mode),
            overlay_anchor: Some(values.overlay_anchor),
            overlay_x: Some(values.overlay_x),
            overlay_y: Some(values.overlay_y),
            overlay_z: Some(values.overlay_z),
            overlay_width_m: Some(values.overlay_width_m),
            overlay_scale: Some(values.overlay_scale),
            overlay_rotation_deg: Some(values.overlay_rotation_deg),
            overlay_opacity: Some(values.overlay_opacity),
            overlay_distance_m: Some(values.overlay_distance_m),
            notification_sound_only: Some(values.notification_sound_only),
            notification_volume: Some(values.notification_volume),
            notification_timeout: Some(values.notification_timeout),
            max_title_length: Some(values.max_title_length),
            max_content_length: Some(values.max_content_length),
            xsoverlay_recovery: Some(values.xsoverlay_recovery),
            xsoverlay_recovery_only_while_steamvr: Some(
                values.xsoverlay_recovery_only_while_steamvr,
            ),
            xsoverlay_recovery_delay_secs: Some(values.xsoverlay_recovery_delay_secs),
            xsoverlay_recovery_max_restarts: Some(values.xsoverlay_recovery_max_restarts),
            auto_exit_with_vr: Some(values.auto_exit_with_vr),
        }
    }

    /// Build a patch containing only the fields that differ from `base`.
    pub fn diff(base: &SettingsValues, current: &SettingsValues) -> Self {
        Self {
            overlay_mode: (current.overlay_mode != base.overlay_mode)
                .then_some(current.overlay_mode),
            overlay_anchor: (current.overlay_anchor != base.overlay_anchor)
                .then_some(current.overlay_anchor),
            overlay_x: (!float_eq(current.overlay_x, base.overlay_x)).then_some(current.overlay_x),
            overlay_y: (!float_eq(current.overlay_y, base.overlay_y)).then_some(current.overlay_y),
            overlay_z: (!float_eq(current.overlay_z, base.overlay_z)).then_some(current.overlay_z),
            overlay_width_m: (!float_eq(current.overlay_width_m, base.overlay_width_m))
                .then_some(current.overlay_width_m),
            overlay_scale: (!float_eq(current.overlay_scale, base.overlay_scale))
                .then_some(current.overlay_scale),
            overlay_rotation_deg: (!float_eq(
                current.overlay_rotation_deg,
                base.overlay_rotation_deg,
            ))
            .then_some(current.overlay_rotation_deg),
            overlay_opacity: (!float_eq(current.overlay_opacity, base.overlay_opacity))
                .then_some(current.overlay_opacity),
            overlay_distance_m: (!float_eq(current.overlay_distance_m, base.overlay_distance_m))
                .then_some(current.overlay_distance_m),
            notification_sound_only: (current.notification_sound_only
                != base.notification_sound_only)
                .then_some(current.notification_sound_only),
            notification_volume: (!float_eq(current.notification_volume, base.notification_volume))
                .then_some(current.notification_volume),
            notification_timeout: (!float_eq(
                current.notification_timeout,
                base.notification_timeout,
            ))
            .then_some(current.notification_timeout),
            max_title_length: (current.max_title_length != base.max_title_length)
                .then_some(current.max_title_length),
            max_content_length: (current.max_content_length != base.max_content_length)
                .then_some(current.max_content_length),
            xsoverlay_recovery: (current.xsoverlay_recovery != base.xsoverlay_recovery)
                .then_some(current.xsoverlay_recovery),
            xsoverlay_recovery_only_while_steamvr: (current.xsoverlay_recovery_only_while_steamvr
                != base.xsoverlay_recovery_only_while_steamvr)
                .then_some(current.xsoverlay_recovery_only_while_steamvr),
            xsoverlay_recovery_delay_secs: (current.xsoverlay_recovery_delay_secs
                != base.xsoverlay_recovery_delay_secs)
                .then_some(current.xsoverlay_recovery_delay_secs),
            xsoverlay_recovery_max_restarts: (current.xsoverlay_recovery_max_restarts
                != base.xsoverlay_recovery_max_restarts)
                .then_some(current.xsoverlay_recovery_max_restarts),
            auto_exit_with_vr: (current.auto_exit_with_vr != base.auto_exit_with_vr)
                .then_some(current.auto_exit_with_vr),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.overlay_mode.is_none()
            && self.overlay_anchor.is_none()
            && self.overlay_x.is_none()
            && self.overlay_y.is_none()
            && self.overlay_z.is_none()
            && self.overlay_width_m.is_none()
            && self.overlay_scale.is_none()
            && self.overlay_rotation_deg.is_none()
            && self.overlay_opacity.is_none()
            && self.overlay_distance_m.is_none()
            && self.notification_sound_only.is_none()
            && self.notification_volume.is_none()
            && self.notification_timeout.is_none()
            && self.max_title_length.is_none()
            && self.max_content_length.is_none()
            && self.xsoverlay_recovery.is_none()
            && self.xsoverlay_recovery_only_while_steamvr.is_none()
            && self.xsoverlay_recovery_delay_secs.is_none()
            && self.xsoverlay_recovery_max_restarts.is_none()
            && self.auto_exit_with_vr.is_none()
    }

    pub fn apply_to_values(&self, values: &mut SettingsValues) {
        if let Some(v) = self.overlay_mode {
            values.overlay_mode = v;
        }
        if let Some(v) = self.overlay_anchor {
            values.overlay_anchor = v;
        }
        if let Some(v) = self.overlay_x {
            values.overlay_x = v;
        }
        if let Some(v) = self.overlay_y {
            values.overlay_y = v;
        }
        if let Some(v) = self.overlay_z {
            values.overlay_z = v;
        }
        if let Some(v) = self.overlay_width_m {
            values.overlay_width_m = v;
        }
        if let Some(v) = self.overlay_scale {
            values.overlay_scale = v;
        }
        if let Some(v) = self.overlay_rotation_deg {
            values.overlay_rotation_deg = v;
        }
        if let Some(v) = self.overlay_opacity {
            values.overlay_opacity = v;
        }
        if let Some(v) = self.overlay_distance_m {
            values.overlay_distance_m = v;
        }
        if let Some(v) = self.notification_sound_only {
            values.notification_sound_only = v;
        }
        if let Some(v) = self.notification_volume {
            values.notification_volume = v;
        }
        if let Some(v) = self.notification_timeout {
            values.notification_timeout = v;
        }
        if let Some(v) = self.max_title_length {
            values.max_title_length = v;
        }
        if let Some(v) = self.max_content_length {
            values.max_content_length = v;
        }
        if let Some(v) = self.xsoverlay_recovery {
            values.xsoverlay_recovery = v;
        }
        if let Some(v) = self.xsoverlay_recovery_only_while_steamvr {
            values.xsoverlay_recovery_only_while_steamvr = v;
        }
        if let Some(v) = self.xsoverlay_recovery_delay_secs {
            values.xsoverlay_recovery_delay_secs = v;
        }
        if let Some(v) = self.xsoverlay_recovery_max_restarts {
            values.xsoverlay_recovery_max_restarts = v;
        }
        if let Some(v) = self.auto_exit_with_vr {
            values.auto_exit_with_vr = v;
        }
    }
}

/// Which editing surface initiated a settings edit or save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditSource {
    Desktop,
    Vr,
}

impl EditSource {
    pub const fn other(self) -> Self {
        match self {
            Self::Desktop => Self::Vr,
            Self::Vr => Self::Desktop,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Desktop => "デスクトップ側",
            Self::Vr => "VR 側",
        }
    }
}

/// Every setting field shared between the Desktop and VR settings surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SharedSetting {
    OverlayMode,
    OverlayAnchor,
    OverlayX,
    OverlayY,
    OverlayZ,
    OverlayWidth,
    OverlayScale,
    OverlayRotation,
    OverlayOpacity,
    OverlayDistance,
    NotificationSoundOnly,
    NotificationVolume,
    NotificationTimeout,
    MaxTitleLength,
    MaxContentLength,
    RecoveryEnabled,
    RecoveryOnlyWhileSteamVr,
    RecoveryDelaySecs,
    RecoveryMaxRestarts,
    AutoExitWithVr,
}

impl SharedSetting {
    /// Complete list of all 20 settings shared between the Desktop and VR surfaces.
    pub const ALL: [Self; 20] = [
        Self::OverlayMode,
        Self::OverlayAnchor,
        Self::OverlayX,
        Self::OverlayY,
        Self::OverlayZ,
        Self::OverlayDistance,
        Self::OverlayWidth,
        Self::OverlayScale,
        Self::OverlayRotation,
        Self::OverlayOpacity,
        Self::NotificationSoundOnly,
        Self::NotificationVolume,
        Self::NotificationTimeout,
        Self::MaxTitleLength,
        Self::MaxContentLength,
        Self::RecoveryEnabled,
        Self::RecoveryOnlyWhileSteamVr,
        Self::RecoveryDelaySecs,
        Self::RecoveryMaxRestarts,
        Self::AutoExitWithVr,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::OverlayMode => SettingId::OverlayMode.spec().label,
            Self::OverlayAnchor => SettingId::OverlayAnchor.spec().label,
            Self::OverlayX => SettingId::OverlayX.spec().label,
            Self::OverlayY => SettingId::OverlayY.spec().label,
            Self::OverlayZ => SettingId::OverlayZ.spec().label,
            Self::OverlayWidth => SettingId::OverlayWidth.spec().label,
            Self::OverlayScale => SettingId::OverlayScale.spec().label,
            Self::OverlayRotation => SettingId::OverlayRotation.spec().label,
            Self::OverlayOpacity => SettingId::OverlayOpacity.spec().label,
            Self::OverlayDistance => SettingId::OverlayDistance.spec().label,
            Self::NotificationSoundOnly => SettingId::NotificationSoundOnly.spec().label,
            Self::NotificationVolume => SettingId::NotificationVolume.spec().label,
            Self::NotificationTimeout => SettingId::NotificationTimeout.spec().label,
            Self::MaxTitleLength => SettingId::MaxTitleLength.spec().label,
            Self::MaxContentLength => SettingId::MaxContentLength.spec().label,
            Self::RecoveryEnabled => SettingId::RecoveryEnabled.spec().label,
            Self::RecoveryOnlyWhileSteamVr => SettingId::RecoveryOnlyWhileSteamVr.spec().label,
            Self::RecoveryDelaySecs => SettingId::RecoveryDelaySecs.spec().label,
            Self::RecoveryMaxRestarts => SettingId::RecoveryMaxRestarts.spec().label,
            Self::AutoExitWithVr => SettingId::AutoExitWithVr.spec().label,
        }
    }
}

/// Why a shared setting field conflicted during save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// Another path already saved a different value after this path's base snapshot.
    SavedByOtherPath,
    /// Another path currently has an unsaved edit on this field.
    UnsavedEditInOtherPath,
}

/// One shared setting field that conflicted on save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldConflict {
    pub field: SharedSetting,
    pub other_source: EditSource,
    pub kind: ConflictKind,
}

/// Result of resolving a save against the current saved settings and the other path's unsaved draft.
#[derive(Clone, Debug, PartialEq)]
pub struct SaveConflictReport {
    /// Effective patch to apply to the current saved settings.
    /// Untouched fields from a stale base are omitted so newer saves from the other path are preserved.
    pub effective_patch: SettingsPatch,
    /// Detected conflicts to surface as a warning.
    pub conflicts: Vec<FieldConflict>,
}

impl SaveConflictReport {
    pub fn has_conflicts(&self) -> bool {
        !self.conflicts.is_empty()
    }

    /// Format a user-facing warning message describing every detected conflict.
    pub fn warning_message(&self) -> Option<String> {
        if self.conflicts.is_empty() {
            return None;
        }
        let mut saved_labels = Vec::new();
        let mut unsaved_labels = Vec::new();
        let other = self.conflicts[0].other_source.label();
        for conflict in &self.conflicts {
            let label = conflict.field.label();
            match conflict.kind {
                ConflictKind::SavedByOtherPath => {
                    if !saved_labels.contains(&label) {
                        saved_labels.push(label);
                    }
                }
                ConflictKind::UnsavedEditInOtherPath => {
                    if !unsaved_labels.contains(&label) {
                        unsaved_labels.push(label);
                    }
                }
            }
        }
        let mut parts = Vec::new();
        if !saved_labels.is_empty() {
            parts.push(format!(
                "{other}で既に変更されていた項目（{}）を上書きしました。",
                saved_labels.join("・")
            ));
        }
        if !unsaved_labels.is_empty() {
            parts.push(format!(
                "{other}に未保存の変更がある項目（{}）と競合しました。",
                unsaved_labels.join("・")
            ));
        }
        Some(parts.join(" "))
    }
}

/// Detect conflicts between `incoming` (edited from `base` on `source`),
/// the latest `current_saved` values, and any `other_unsaved` draft on `source.other()`.
///
/// Fields that the caller did not change relative to `base` are dropped from `effective_patch`
/// when `current_saved` has already moved on, preventing accidental clobbering of another path's
/// saved edits. Explicitly edited conflicting fields remain in `effective_patch` and are reported
/// in `conflicts` so the host saves them and returns a warning.
pub fn resolve_save_conflicts(
    source: EditSource,
    base: &SettingsValues,
    current_saved: &SettingsValues,
    incoming: &SettingsPatch,
    other_unsaved: Option<&SettingsPatch>,
) -> SaveConflictReport {
    struct ConflictResolver<'a> {
        other_source: EditSource,
        base: &'a SettingsValues,
        current_saved: &'a SettingsValues,
        incoming: &'a SettingsPatch,
        other_unsaved: Option<&'a SettingsPatch>,
        conflicts: Vec<FieldConflict>,
    }

    impl ConflictResolver<'_> {
        fn resolve<T: Copy>(
            &mut self,
            field: SharedSetting,
            value: fn(&SettingsValues) -> T,
            patch_value: fn(&SettingsPatch) -> Option<T>,
            eq: fn(T, T) -> bool,
        ) -> Option<T> {
            let new_val = patch_value(self.incoming)?;
            let base_val = value(self.base);
            let saved_val = value(self.current_saved);
            let other_draft_val = self.other_unsaved.and_then(patch_value);

            let caller_changed = !eq(new_val, base_val);
            let saved_changed = !eq(saved_val, base_val);
            let differs_from_saved = !eq(new_val, saved_val);

            if !caller_changed && saved_changed {
                return None;
            }
            if caller_changed && saved_changed && differs_from_saved {
                self.conflicts.push(FieldConflict {
                    field,
                    other_source: self.other_source,
                    kind: ConflictKind::SavedByOtherPath,
                });
            }
            if caller_changed && other_draft_val.is_some_and(|other_val| !eq(other_val, new_val)) {
                self.conflicts.push(FieldConflict {
                    field,
                    other_source: self.other_source,
                    kind: ConflictKind::UnsavedEditInOtherPath,
                });
            }
            Some(new_val)
        }
    }

    let mut resolver = ConflictResolver {
        other_source: source.other(),
        base,
        current_saved,
        incoming,
        other_unsaved,
        conflicts: Vec::new(),
    };
    let effective_patch = SettingsPatch {
        overlay_mode: resolver.resolve(
            SharedSetting::OverlayMode,
            |v| v.overlay_mode,
            |p| p.overlay_mode,
            |a, b| a == b,
        ),
        overlay_anchor: resolver.resolve(
            SharedSetting::OverlayAnchor,
            |v| v.overlay_anchor,
            |p| p.overlay_anchor,
            |a, b| a == b,
        ),
        overlay_x: resolver.resolve(
            SharedSetting::OverlayX,
            |v| v.overlay_x,
            |p| p.overlay_x,
            float_eq,
        ),
        overlay_y: resolver.resolve(
            SharedSetting::OverlayY,
            |v| v.overlay_y,
            |p| p.overlay_y,
            float_eq,
        ),
        overlay_z: resolver.resolve(
            SharedSetting::OverlayZ,
            |v| v.overlay_z,
            |p| p.overlay_z,
            float_eq,
        ),
        overlay_width_m: resolver.resolve(
            SharedSetting::OverlayWidth,
            |v| v.overlay_width_m,
            |p| p.overlay_width_m,
            float_eq,
        ),
        overlay_scale: resolver.resolve(
            SharedSetting::OverlayScale,
            |v| v.overlay_scale,
            |p| p.overlay_scale,
            float_eq,
        ),
        overlay_rotation_deg: resolver.resolve(
            SharedSetting::OverlayRotation,
            |v| v.overlay_rotation_deg,
            |p| p.overlay_rotation_deg,
            float_eq,
        ),
        overlay_opacity: resolver.resolve(
            SharedSetting::OverlayOpacity,
            |v| v.overlay_opacity,
            |p| p.overlay_opacity,
            float_eq,
        ),
        overlay_distance_m: resolver.resolve(
            SharedSetting::OverlayDistance,
            |v| v.overlay_distance_m,
            |p| p.overlay_distance_m,
            float_eq,
        ),
        notification_sound_only: resolver.resolve(
            SharedSetting::NotificationSoundOnly,
            |v| v.notification_sound_only,
            |p| p.notification_sound_only,
            |a, b| a == b,
        ),
        notification_volume: resolver.resolve(
            SharedSetting::NotificationVolume,
            |v| v.notification_volume,
            |p| p.notification_volume,
            float_eq,
        ),
        notification_timeout: resolver.resolve(
            SharedSetting::NotificationTimeout,
            |v| v.notification_timeout,
            |p| p.notification_timeout,
            float_eq,
        ),
        max_title_length: resolver.resolve(
            SharedSetting::MaxTitleLength,
            |v| v.max_title_length,
            |p| p.max_title_length,
            |a, b| a == b,
        ),
        max_content_length: resolver.resolve(
            SharedSetting::MaxContentLength,
            |v| v.max_content_length,
            |p| p.max_content_length,
            |a, b| a == b,
        ),
        xsoverlay_recovery: resolver.resolve(
            SharedSetting::RecoveryEnabled,
            |v| v.xsoverlay_recovery,
            |p| p.xsoverlay_recovery,
            |a, b| a == b,
        ),
        xsoverlay_recovery_only_while_steamvr: resolver.resolve(
            SharedSetting::RecoveryOnlyWhileSteamVr,
            |v| v.xsoverlay_recovery_only_while_steamvr,
            |p| p.xsoverlay_recovery_only_while_steamvr,
            |a, b| a == b,
        ),
        xsoverlay_recovery_delay_secs: resolver.resolve(
            SharedSetting::RecoveryDelaySecs,
            |v| v.xsoverlay_recovery_delay_secs,
            |p| p.xsoverlay_recovery_delay_secs,
            |a, b| a == b,
        ),
        xsoverlay_recovery_max_restarts: resolver.resolve(
            SharedSetting::RecoveryMaxRestarts,
            |v| v.xsoverlay_recovery_max_restarts,
            |p| p.xsoverlay_recovery_max_restarts,
            |a, b| a == b,
        ),
        auto_exit_with_vr: resolver.resolve(
            SharedSetting::AutoExitWithVr,
            |v| v.auto_exit_with_vr,
            |p| p.auto_exit_with_vr,
            |a, b| a == b,
        ),
    };

    SaveConflictReport {
        effective_patch,
        conflicts: resolver.conflicts,
    }
}

fn float_eq(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9
}

/// Commands emitted by pure page operations for the existing host `Runtime::execute` path.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum SettingsCommand {
    Request(Box<SettingsRequest>),
    SaveSettings(SettingsPatch),
    PauseRecovery,
    ResumeRecovery,
    RestartXsOverlay,
    TestNotification,
    PreviewOverlay,
}

/// Input-time reservation. The base travels with the edit, never with a worker cache.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsRequest {
    pub id: u64,
    pub base: SettingsValues,
    pub pending_save: SettingsPatch,
    pub command: SettingsCommand,
}

pub trait DashboardCommandSink {
    fn submit(&self, page: &SettingsPage, command: SettingsCommand) -> Result<Option<u64>, String>;
}

impl DashboardCommandSink for tokio::sync::mpsc::UnboundedSender<SettingsCommand> {
    fn submit(&self, _: &SettingsPage, command: SettingsCommand) -> Result<Option<u64>, String> {
        self.send(command)
            .map(|_| None)
            .map_err(|_| "操作を送信できませんでした。".into())
    }
}

type ReserveInput =
    dyn Fn(&SettingsPage, SettingsCommand) -> Result<Option<u64>, String> + Send + Sync;
#[derive(Clone)]
pub struct SettingsInputSender(std::sync::Arc<ReserveInput>);
impl SettingsInputSender {
    pub fn new(
        reserve: impl Fn(&SettingsPage, SettingsCommand) -> Result<Option<u64>, String>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self(std::sync::Arc::new(reserve))
    }
}
impl DashboardCommandSink for SettingsInputSender {
    fn submit(&self, page: &SettingsPage, command: SettingsCommand) -> Result<Option<u64>, String> {
        (self.0)(page, command)
    }
}
impl From<tokio::sync::mpsc::UnboundedSender<SettingsCommand>> for SettingsInputSender {
    fn from(sender: tokio::sync::mpsc::UnboundedSender<SettingsCommand>) -> Self {
        Self::new(move |_, command| {
            sender
                .send(command)
                .map(|_| None)
                .map_err(|_| "操作を送信できませんでした。".into())
        })
    }
}

/// Non-secret host state delivered to the Dashboard.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsSnapshot {
    pub values: SettingsValues,
    pub revision: u64,
    pub recovery_status: RecoveryStatus,
    pub warning: Option<String>,
    pub error: Option<String>,
    /// True only for a response to a Dashboard command.
    pub command_response: bool,
    pub response_id: Option<u64>,
}

/// Host command boundary implemented by the desktop `Runtime` and unit-test fakes.
pub trait SettingsHost {
    type View;

    fn execute_command(&self, command: SettingsCommand) -> Result<Self::View, String>;

    /// Execute a settings save carrying the caller's base snapshot for conflict detection.
    fn save_settings_with_base(
        &self,
        base: &SettingsValues,
        patch: SettingsPatch,
    ) -> Result<Self::View, String> {
        let _ = base;
        self.execute_command(SettingsCommand::SaveSettings(patch))
    }

    /// Publish VR-side unsaved edits to the host for cross-path conflict checks and update gating.
    fn publish_vr_draft(&self, _unsaved: Option<SettingsPatch>) {}
}

/// Dispatch a page command through the host's existing command path.
pub fn dispatch_command<H: SettingsHost>(
    host: &H,
    command: SettingsCommand,
) -> Result<H::View, String> {
    host.execute_command(command)
}

/// Dispatch a command originating from `page`, syncing any unsaved VR draft and attaching
/// `page.saved_values()` on save so the host can detect conflicts against other editing paths.
pub fn dispatch_page_command<H: SettingsHost>(
    host: &H,
    page: &SettingsPage,
    command: SettingsCommand,
) -> Result<H::View, String> {
    host.publish_vr_draft(page.unsaved_patch_if_dirty());
    match command {
        SettingsCommand::SaveSettings(patch) => {
            host.save_settings_with_base(page.saved_values(), patch)
        }
        other => host.execute_command(other),
    }
}

/// Payload submitted by the settings page test notification action.
#[derive(Clone, Debug, PartialEq)]
pub struct TestNotificationRequest {
    pub title: String,
    pub content: String,
    pub sound_path: String,
    pub volume: f64,
    pub duration: f64,
}

/// Existing notification delivery path boundary (implemented for [`XsOverlaySender`] and fakes).
pub trait TestNotificationSink {
    fn send_test_notification(&self, request: &TestNotificationRequest) -> Result<(), String>;
}

impl TestNotificationSink for XsOverlaySender {
    fn send_test_notification(&self, request: &TestNotificationRequest) -> Result<(), String> {
        if self.try_send_notification(
            &request.title,
            &request.content,
            None,
            &request.sound_path,
            request.volume,
            request.duration,
        ) {
            Ok(())
        } else {
            Err("テスト通知を送信キューへ追加できませんでした。接続を確認してください。".into())
        }
    }
}

/// Execute the page's Test Notification action through the existing notification path.
///
/// Validates the current page settings and forwards the request to `sink`.
/// Returns an error when the overlay is disabled, settings are invalid, or delivery fails.
pub fn trigger_test_notification(
    page: &SettingsPage,
    sound_path: &str,
    volume: f64,
    sound_only: bool,
    sink: &impl TestNotificationSink,
) -> Result<SettingsPage, String> {
    let change = activate_setting(page, SettingId::TestNotification).map_err(String::from)?;
    debug_assert_eq!(change.command, Some(SettingsCommand::TestNotification));
    if change.page.values.overlay_mode == OverlayMode::Disabled {
        return Err("オーバーレイが無効になっているため、テスト通知を送信できません。".into());
    }
    change.page.values.validate().map_err(String::from)?;
    schema::SettingKey::NotificationVolume
        .number_spec()
        .validate(volume)
        .map_err(String::from)?;
    if sound_only {
        schema::SOUND_ONLY_CONDITION
            .check_audible(!sound_path.is_empty(), volume)
            .map_err(String::from)?;
    }
    let request = TestNotificationRequest {
        title: TEST_NOTIFICATION_TITLE.into(),
        content: TEST_NOTIFICATION_BODY.into(),
        sound_path: sound_path.into(),
        volume,
        duration: change.page.values.notification_timeout,
    };
    sink.send_test_notification(&request)?;
    Ok(change.page)
}

/// Result of running an overlay preview operation from [`SettingsPage`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PreviewOutcome {
    /// Preview is disabled by current settings (`OverlayMode::Disabled`, `OverlayMode::Xsoverlay`,
    /// or `sound_only`); no display calls were made.
    Disabled,
    /// Preview was calculated with [`overlay_placement`] and shown via the display path.
    Displayed(OverlayPlacement),
}

/// Display path boundary for overlay placement preview, backed by [`OpenVrOverlay`].
pub trait OverlayPreviewDisplay {
    fn controller_indices(&self) -> (Option<u32>, Option<u32>);

    fn show_preview(
        &mut self,
        placement: OverlayPlacement,
        title: &str,
        body: &str,
    ) -> Result<(), String>;

    fn hide_preview(&mut self) -> Result<(), String>;
}

/// Adapts the existing [`OpenVrOverlay`] and [`overlay_render::OverlayFonts`] display path
/// to [`OverlayPreviewDisplay`].
pub struct OpenVrPreviewDisplay<'a> {
    overlay: &'a mut OpenVrOverlay,
    fonts: &'a mut overlay_render::OverlayFonts,
}

impl<'a> OpenVrPreviewDisplay<'a> {
    pub fn new(
        overlay: &'a mut OpenVrOverlay,
        fonts: &'a mut overlay_render::OverlayFonts,
    ) -> Self {
        Self { overlay, fonts }
    }
}

impl OverlayPreviewDisplay for OpenVrPreviewDisplay<'_> {
    fn controller_indices(&self) -> (Option<u32>, Option<u32>) {
        self.overlay.controller_indices()
    }

    fn show_preview(
        &mut self,
        placement: OverlayPlacement,
        title: &str,
        body: &str,
    ) -> Result<(), String> {
        self.overlay
            .set_width(placement.width_m)
            .map_err(|error| error.to_string())?;
        self.overlay
            .set_transform(placement.transform)
            .map_err(|error| error.to_string())?;
        let fonts = &mut *self.fonts;
        self.overlay
            .present(Some(placement.opacity), || {
                Ok(overlay_render::render_notification(fonts, title, body))
            })
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn hide_preview(&mut self) -> Result<(), String> {
        self.overlay
            .present(None, || unreachable!("hidden overlays do not render"))
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// Compute placement via the existing [`overlay_placement`] function and display a preview
/// through `display`.
///
/// When native overlay display is disabled (`OverlayMode::Disabled`, `OverlayMode::Xsoverlay`,
/// or `sound_only`), this returns `Ok(PreviewOutcome::Disabled)` without invoking `display`.
pub fn preview_overlay(
    page: &SettingsPage,
    sound_only: bool,
    display: &mut impl OverlayPreviewDisplay,
) -> Result<PreviewOutcome, String> {
    if sound_only || !page.values.native_overlay_enabled() {
        return Ok(PreviewOutcome::Disabled);
    }
    let mut config = Config::default();
    page.values.apply_to_config(&mut config);
    let (left, right) = display.controller_indices();
    let placement = overlay_placement(&config, left, right)
        .map_err(String::from)?
        .ok_or_else(|| {
            "選択したコントローラーが接続されていないため、プレビューを表示できません。".to_string()
        })?;
    display.show_preview(
        placement,
        PREVIEW_NOTIFICATION_TITLE,
        PREVIEW_NOTIFICATION_BODY,
    )?;
    Ok(PreviewOutcome::Displayed(placement))
}

/// Hide an active overlay preview through the existing display path.
pub fn hide_overlay_preview(display: &mut impl OverlayPreviewDisplay) -> Result<(), String> {
    display.hide_preview()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusDirection {
    Next,
    Previous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepDirection {
    Increase,
    Decrease,
}

/// Pure result of a value change or button operation on [`SettingsPage`].
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsChange {
    pub page: SettingsPage,
    pub command: Option<SettingsCommand>,
}

/// State of the VR settings page model.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsPage {
    pub pending_request: Option<u64>,
    pub pending_edits: SettingsPatch,
    pub values: SettingsValues,
    saved_values: SettingsValues,
    saved_revision: u64,
    pub recovery_status: RecoveryStatus,
    active_tab: SettingsTab,
    focused: SettingId,
    pub last_error: Option<String>,
    pub last_warning: Option<String>,
}

impl SettingsPage {
    pub fn new(values: SettingsValues, recovery_status: RecoveryStatus) -> Self {
        Self {
            pending_request: None,
            pending_edits: SettingsPatch::default(),
            saved_values: values.clone(),
            saved_revision: 0,
            values,
            recovery_status,
            active_tab: SettingsTab::ALL[0],
            focused: SettingId::ALL[0],
            last_error: None,
            last_warning: None,
        }
    }

    pub fn from_config(config: &Config) -> Self {
        let recovery_status = RecoveryStatus {
            state: if config.xsoverlay_recovery {
                RecoveryState::Idle
            } else {
                RecoveryState::Disabled
            },
            restarts: 0,
            next_attempt_in: None,
        };
        Self::new(SettingsValues::from_config(config), recovery_status)
    }

    /// Refresh values and live statuses from a host snapshot while preserving focus.
    pub fn with_snapshot(&self, values: SettingsValues, recovery_status: RecoveryStatus) -> Self {
        self.with_saved_snapshot(self.saved_revision, values, recovery_status, None)
    }

    /// Refresh from a saved host snapshot, recording its revision and any conflict warning.
    pub fn with_saved_snapshot(
        &self,
        revision: u64,
        values: SettingsValues,
        recovery_status: RecoveryStatus,
        warning: Option<String>,
    ) -> Self {
        Self {
            pending_request: None,
            pending_edits: SettingsPatch::default(),
            saved_values: values.clone(),
            saved_revision: revision,
            values,
            recovery_status,
            active_tab: self.active_tab,
            focused: self.focused,
            last_error: None,
            last_warning: warning,
        }
    }

    pub fn pending_save_patch(&self, explicit: &SettingsPatch) -> SettingsPatch {
        let mut patch = self.unsaved_patch();
        patch.overlay(&self.pending_edits);
        patch.overlay(explicit);
        patch
    }

    pub fn saved_values(&self) -> &SettingsValues {
        &self.saved_values
    }

    pub fn saved_revision(&self) -> u64 {
        self.saved_revision
    }

    /// Return a patch containing only VR-side changes not yet confirmed saved.
    pub fn unsaved_patch(&self) -> SettingsPatch {
        SettingsPatch::diff(&self.saved_values, &self.values)
    }

    /// Return the unsaved VR-side patch if any field differs from `saved_values`.
    pub fn unsaved_patch_if_dirty(&self) -> Option<SettingsPatch> {
        let patch = self.unsaved_patch();
        (!patch.is_empty()).then_some(patch)
    }

    /// Whether the VR settings page has edits not yet confirmed saved by the host.
    pub fn is_dirty(&self) -> bool {
        !self.unsaved_patch().is_empty()
    }

    /// Revert unsaved VR edits back to the last saved snapshot.
    pub fn discard_unsaved(&self) -> Self {
        let mut next = self.clone();
        next.values = self.saved_values.clone();
        next.pending_edits = SettingsPatch::default();
        next.pending_request = None;
        next.last_error = None;
        next
    }

    /// Build a host preview command when native overlay preview is enabled by settings.
    pub fn preview_command(&self, sound_only: bool) -> Option<SettingsCommand> {
        (!sound_only && self.values.native_overlay_enabled())
            .then_some(SettingsCommand::PreviewOverlay)
    }

    pub fn active_tab(&self) -> SettingsTab {
        self.active_tab
    }

    pub fn focused(&self) -> SettingId {
        self.focused
    }

    pub fn is_item_visible(&self, _item: SettingId) -> bool {
        true
    }

    pub fn visible_items(&self) -> Vec<SettingId> {
        SettingId::ALL
            .into_iter()
            .filter(|&item| self.is_item_visible(item))
            .collect()
    }

    pub fn tab_items(&self, tab: SettingsTab) -> Vec<SettingId> {
        SettingId::ALL
            .into_iter()
            .filter(|&item| item.tab() == tab && self.is_item_visible(item))
            .collect()
    }

    pub fn active_tab_items(&self) -> Vec<SettingId> {
        self.tab_items(self.active_tab)
    }

    /// Notice explaining which settings stay on PC DiToVR and why.
    pub const fn pc_only_settings_notice() -> (&'static str, &'static str, &'static str) {
        (
            schema::VR_DESKTOP_ONLY_TITLE,
            schema::VR_DESKTOP_ONLY_SUMMARY,
            schema::VR_DESKTOP_ONLY_REASON,
        )
    }

    /// Reason why "通知音のみ" cannot currently be enabled, if any.
    pub fn sound_only_disabled_reason(&self) -> Option<&'static str> {
        if schema::SOUND_ONLY_CONDITION
            .check_audible(
                self.values.notification_sound_configured,
                self.values.notification_volume,
            )
            .is_err()
        {
            Some(schema::SOUND_ONLY_CONDITION.disabled_reason())
        } else {
            None
        }
    }

    pub fn value_of(&self, item: SettingId) -> SettingValue {
        match item {
            SettingId::OverlayMode => SettingValue::OverlayMode(self.values.overlay_mode),
            SettingId::OverlayAnchor => SettingValue::OverlayAnchor(self.values.overlay_anchor),
            SettingId::OverlayX => SettingValue::Number(self.values.overlay_x),
            SettingId::OverlayY => SettingValue::Number(self.values.overlay_y),
            SettingId::OverlayZ => SettingValue::Number(self.values.overlay_z),
            SettingId::OverlayDistance => SettingValue::Number(self.values.overlay_distance_m),
            SettingId::OverlayWidth => SettingValue::Number(self.values.overlay_width_m),
            SettingId::OverlayScale => SettingValue::Number(self.values.overlay_scale),
            SettingId::OverlayRotation => SettingValue::Number(self.values.overlay_rotation_deg),
            SettingId::OverlayOpacity => SettingValue::Number(self.values.overlay_opacity),
            SettingId::NotificationSoundOnly => {
                SettingValue::Bool(self.values.notification_sound_only)
            }
            SettingId::NotificationVolume => {
                let divisor = schema::SettingKey::NotificationVolume
                    .number_spec()
                    .config_divisor;
                SettingValue::Number(round_step(self.values.notification_volume * divisor))
            }
            SettingId::NotificationTimeout => {
                SettingValue::Number(self.values.notification_timeout)
            }
            SettingId::MaxTitleLength => SettingValue::Number(self.values.max_title_length as f64),
            SettingId::MaxContentLength => {
                SettingValue::Number(self.values.max_content_length as f64)
            }
            SettingId::RecoveryEnabled => SettingValue::Bool(self.values.xsoverlay_recovery),
            SettingId::RecoveryOnlyWhileSteamVr => {
                SettingValue::Bool(self.values.xsoverlay_recovery_only_while_steamvr)
            }
            SettingId::RecoveryDelaySecs => {
                SettingValue::Number(f64::from(self.values.xsoverlay_recovery_delay_secs))
            }
            SettingId::RecoveryMaxRestarts => {
                SettingValue::Number(f64::from(self.values.xsoverlay_recovery_max_restarts))
            }
            SettingId::AutoExitWithVr => SettingValue::Bool(self.values.auto_exit_with_vr),
            SettingId::RecoveryPauseToggle
            | SettingId::RecoveryRestart
            | SettingId::PreviewOverlay
            | SettingId::TestNotification
            | SettingId::ResetDefaults => SettingValue::Action,
        }
    }
}

/// Move focus circularly to the next or previous visible item.
pub fn move_focus(page: &SettingsPage, direction: FocusDirection) -> SettingsPage {
    let items = page.visible_items();
    move_focus_in(page, &items, direction)
}

fn move_focus_in(
    page: &SettingsPage,
    items: &[SettingId],
    direction: FocusDirection,
) -> SettingsPage {
    if items.is_empty() {
        return page.clone();
    }
    let current = items
        .iter()
        .position(|&item| item == page.focused)
        .unwrap_or(0);
    let next_index = match direction {
        FocusDirection::Next => (current + 1) % items.len(),
        FocusDirection::Previous => (current + items.len() - 1) % items.len(),
    };
    let mut next = page.clone();
    next.focused = items[next_index];
    next.active_tab = next.focused.tab();
    next
}

/// Switch the active category tab and move focus to the tab's first item if needed.
pub fn select_tab(page: &SettingsPage, tab: SettingsTab) -> SettingsPage {
    let mut next = page.clone();
    next.active_tab = tab;
    if next.focused.tab() != tab {
        if let Some(first) = next.tab_items(tab).into_iter().next() {
            next.focused = first;
        }
    }
    next
}

/// Move focus directly to a specific visible item.
pub fn focus_item(page: &SettingsPage, item: SettingId) -> Result<SettingsPage, &'static str> {
    let mut next = page.clone();
    next.focused = item;
    next.active_tab = item.tab();
    Ok(next)
}

/// Step the currently focused setting item up or down.
pub fn step_focused(
    page: &SettingsPage,
    direction: StepDirection,
) -> Result<SettingsChange, &'static str> {
    step_setting(page, page.focused, direction)
}

/// Step a specific setting item up or down by one increment.
pub fn step_setting(
    page: &SettingsPage,
    item: SettingId,
    direction: StepDirection,
) -> Result<SettingsChange, &'static str> {
    let focused_page = focus_item(page, item)?;
    match item {
        SettingId::OverlayMode => {
            let next_index = cycle_index(
                schema::OVERLAY_MODE_OPTIONS.len(),
                schema::overlay_mode_index(focused_page.values.overlay_mode),
                direction,
            );
            let next_mode = schema::overlay_mode_from_index(next_index);
            update_overlay_mode(&focused_page, next_mode)
        }
        SettingId::OverlayAnchor => {
            let next_index = cycle_index(
                schema::OVERLAY_ANCHOR_OPTIONS.len(),
                schema::overlay_anchor_index(focused_page.values.overlay_anchor),
                direction,
            );
            let next_anchor = schema::overlay_anchor_from_index(next_index);
            let mut next_values = focused_page.values.clone();
            next_values.overlay_anchor = next_anchor;
            next_values.validate()?;
            let mut next_page = focused_page;
            next_page.values = next_values;
            next_page.last_error = None;
            Ok(SettingsChange {
                page: next_page,
                command: Some(SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_anchor: Some(next_anchor),
                    ..SettingsPatch::default()
                })),
            })
        }
        SettingId::NotificationSoundOnly => update_notification_sound_only(
            &focused_page,
            !focused_page.values.notification_sound_only,
        ),
        SettingId::OverlayX
        | SettingId::OverlayY
        | SettingId::OverlayZ
        | SettingId::OverlayDistance
        | SettingId::OverlayWidth
        | SettingId::OverlayScale
        | SettingId::OverlayRotation
        | SettingId::OverlayOpacity
        | SettingId::NotificationVolume
        | SettingId::NotificationTimeout
        | SettingId::MaxTitleLength
        | SettingId::MaxContentLength
        | SettingId::RecoveryDelaySecs
        | SettingId::RecoveryMaxRestarts => match (item.spec().step, focused_page.value_of(item)) {
            (Some(step), SettingValue::Number(current)) => {
                let delta = match direction {
                    StepDirection::Increase => step,
                    StepDirection::Decrease => -step,
                };
                let candidate = round_step(current + delta);
                set_numeric_setting(&focused_page, item, candidate)
            }
            _ => Err(NON_NUMERIC_ITEM),
        },
        SettingId::RecoveryEnabled => {
            let want_enabled = direction == StepDirection::Increase;
            if focused_page.values.xsoverlay_recovery == want_enabled {
                return Ok(no_command(focused_page));
            }
            update_recovery_enabled(&focused_page, want_enabled)
        }
        SettingId::RecoveryOnlyWhileSteamVr => {
            let want_enabled = direction == StepDirection::Increase;
            if focused_page.values.xsoverlay_recovery_only_while_steamvr == want_enabled {
                return Ok(no_command(focused_page));
            }
            update_recovery_only_while_steamvr(&focused_page, want_enabled)
        }
        SettingId::AutoExitWithVr => {
            let want_enabled = direction == StepDirection::Increase;
            if focused_page.values.auto_exit_with_vr == want_enabled {
                return Ok(no_command(focused_page));
            }
            update_auto_exit_with_vr(&focused_page, want_enabled)
        }
        SettingId::RecoveryPauseToggle
        | SettingId::RecoveryRestart
        | SettingId::PreviewOverlay
        | SettingId::TestNotification
        | SettingId::ResetDefaults => Err(NON_STEPPABLE_ITEM),
    }
}

/// Set a numeric setting directly, rejecting out-of-range or non-finite values via existing validators.
pub fn set_numeric_setting(
    page: &SettingsPage,
    item: SettingId,
    value: f64,
) -> Result<SettingsChange, &'static str> {
    let focused_page = focus_item(page, item)?;
    let mut next_values = focused_page.values.clone();
    let mut patch = SettingsPatch::default();
    match item {
        SettingId::OverlayX => {
            next_values.overlay_x = value;
            patch.overlay_x = Some(value);
        }
        SettingId::OverlayY => {
            next_values.overlay_y = value;
            patch.overlay_y = Some(value);
        }
        SettingId::OverlayZ => {
            next_values.overlay_z = value;
            patch.overlay_z = Some(value);
        }
        SettingId::OverlayDistance => {
            next_values.overlay_distance_m = value;
            patch.overlay_distance_m = Some(value);
        }
        SettingId::OverlayWidth => {
            next_values.overlay_width_m = value;
            patch.overlay_width_m = Some(value);
        }
        SettingId::OverlayScale => {
            next_values.overlay_scale = value;
            patch.overlay_scale = Some(value);
        }
        SettingId::OverlayRotation => {
            next_values.overlay_rotation_deg = value;
            patch.overlay_rotation_deg = Some(value);
        }
        SettingId::OverlayOpacity => {
            next_values.overlay_opacity = value;
            patch.overlay_opacity = Some(value);
        }
        SettingId::NotificationVolume => {
            let number = schema::SettingKey::NotificationVolume.number_spec();
            if !number.contains(value) {
                return Err(number.validation_error);
            }
            let scaled = round_step(value / number.config_divisor);
            next_values.notification_volume = scaled;
            patch.notification_volume = Some(scaled);
        }
        SettingId::NotificationTimeout => {
            next_values.notification_timeout = value;
            patch.notification_timeout = Some(value);
        }
        SettingId::MaxTitleLength => {
            let number = schema::SettingKey::MaxTitleLength.number_spec();
            if !number.contains(value) || value.fract() != 0.0 {
                return Err(number.validation_error);
            }
            let length = value as usize;
            next_values.max_title_length = length;
            patch.max_title_length = Some(length);
        }
        SettingId::MaxContentLength => {
            let number = schema::SettingKey::MaxContentLength.number_spec();
            if !number.contains(value) || value.fract() != 0.0 {
                return Err(number.validation_error);
            }
            let length = value as usize;
            next_values.max_content_length = length;
            patch.max_content_length = Some(length);
        }
        SettingId::RecoveryDelaySecs => {
            let number = schema::SettingKey::XsOverlayRecoveryDelaySecs.number_spec();
            if !number.contains(value) || value.fract() != 0.0 {
                return Err(number.validation_error);
            }
            let secs = value as u32;
            next_values.xsoverlay_recovery_delay_secs = secs;
            patch.xsoverlay_recovery_delay_secs = Some(secs);
        }
        SettingId::RecoveryMaxRestarts => {
            let number = schema::SettingKey::XsOverlayRecoveryMaxRestarts.number_spec();
            if !number.contains(value) || value.fract() != 0.0 {
                return Err(number.validation_error);
            }
            let restarts = value as u32;
            next_values.xsoverlay_recovery_max_restarts = restarts;
            patch.xsoverlay_recovery_max_restarts = Some(restarts);
        }
        _ => return Err(NON_NUMERIC_ITEM),
    }
    next_values.validate()?;
    let mut next_page = focused_page;
    next_page.values = next_values;
    next_page.last_error = None;
    Ok(SettingsChange {
        page: next_page,
        command: Some(SettingsCommand::SaveSettings(patch)),
    })
}

/// Activate (press/toggle) the currently focused item.
pub fn activate_focused(page: &SettingsPage) -> Result<SettingsChange, &'static str> {
    activate_setting(page, page.focused)
}

/// Activate (press/toggle) a specific setting item.
pub fn activate_setting(
    page: &SettingsPage,
    item: SettingId,
) -> Result<SettingsChange, &'static str> {
    let focused_page = focus_item(page, item)?;
    match item {
        SettingId::OverlayMode | SettingId::OverlayAnchor | SettingId::NotificationSoundOnly => {
            step_setting(&focused_page, item, StepDirection::Increase)
        }
        SettingId::OverlayX
        | SettingId::OverlayY
        | SettingId::OverlayZ
        | SettingId::OverlayDistance
        | SettingId::OverlayWidth
        | SettingId::OverlayScale
        | SettingId::OverlayRotation
        | SettingId::OverlayOpacity
        | SettingId::NotificationVolume
        | SettingId::NotificationTimeout
        | SettingId::MaxTitleLength
        | SettingId::MaxContentLength
        | SettingId::RecoveryDelaySecs
        | SettingId::RecoveryMaxRestarts => Ok(no_command(focused_page)),
        SettingId::RecoveryEnabled => {
            update_recovery_enabled(&focused_page, !focused_page.values.xsoverlay_recovery)
        }
        SettingId::RecoveryOnlyWhileSteamVr => update_recovery_only_while_steamvr(
            &focused_page,
            !focused_page.values.xsoverlay_recovery_only_while_steamvr,
        ),
        SettingId::AutoExitWithVr => {
            update_auto_exit_with_vr(&focused_page, !focused_page.values.auto_exit_with_vr)
        }
        SettingId::RecoveryPauseToggle => {
            let command = if matches!(
                focused_page.recovery_status.state,
                RecoveryState::Paused | RecoveryState::Exhausted
            ) {
                SettingsCommand::ResumeRecovery
            } else {
                SettingsCommand::PauseRecovery
            };
            let mut next_page = focused_page;
            next_page.last_error = None;
            Ok(SettingsChange {
                page: next_page,
                command: Some(command),
            })
        }
        SettingId::RecoveryRestart => {
            let mut next_page = focused_page;
            next_page.last_error = None;
            Ok(SettingsChange {
                page: next_page,
                command: Some(SettingsCommand::RestartXsOverlay),
            })
        }
        SettingId::TestNotification => {
            let mut next_page = focused_page;
            next_page.last_error = None;
            Ok(SettingsChange {
                page: next_page,
                command: Some(SettingsCommand::TestNotification),
            })
        }
        SettingId::PreviewOverlay => {
            let mut next_page = focused_page;
            next_page.last_error = None;
            Ok(SettingsChange {
                page: next_page,
                command: Some(SettingsCommand::PreviewOverlay),
            })
        }
        SettingId::ResetDefaults => {
            let mut defaults = SettingsValues::defaults();
            defaults.overlay_mode = focused_page.values.overlay_mode;
            defaults.notification_sound_configured =
                focused_page.values.notification_sound_configured;
            defaults.validate()?;
            let patch = SettingsPatch::from_values(&defaults);
            let mut next_page = focused_page;
            next_page.values = defaults;
            next_page.last_error = None;
            Ok(SettingsChange {
                page: next_page,
                command: Some(SettingsCommand::SaveSettings(patch)),
            })
        }
    }
}

fn no_command(mut page: SettingsPage) -> SettingsChange {
    page.last_error = None;
    SettingsChange {
        page,
        command: None,
    }
}

fn update_overlay_mode(
    page: &SettingsPage,
    mode: OverlayMode,
) -> Result<SettingsChange, &'static str> {
    let mut next_values = page.values.clone();
    next_values.overlay_mode = mode;
    next_values.validate()?;
    let mut next_page = page.clone();
    next_page.values = next_values;
    next_page.last_error = None;
    Ok(SettingsChange {
        page: next_page,
        command: Some(SettingsCommand::SaveSettings(SettingsPatch {
            overlay_mode: Some(mode),
            ..SettingsPatch::default()
        })),
    })
}

fn update_notification_sound_only(
    page: &SettingsPage,
    enabled: bool,
) -> Result<SettingsChange, &'static str> {
    let mut next_values = page.values.clone();
    next_values.notification_sound_only = enabled;
    next_values.validate()?;
    let mut next_page = page.clone();
    next_page.values = next_values;
    next_page.last_error = None;
    Ok(SettingsChange {
        page: next_page,
        command: Some(SettingsCommand::SaveSettings(SettingsPatch {
            notification_sound_only: Some(enabled),
            ..SettingsPatch::default()
        })),
    })
}

fn update_recovery_enabled(
    page: &SettingsPage,
    enabled: bool,
) -> Result<SettingsChange, &'static str> {
    let mut next_values = page.values.clone();
    next_values.xsoverlay_recovery = enabled;
    next_values.validate()?;
    let mut next_page = page.clone();
    next_page.values = next_values;
    next_page.last_error = None;
    Ok(SettingsChange {
        page: next_page,
        command: Some(SettingsCommand::SaveSettings(SettingsPatch {
            xsoverlay_recovery: Some(enabled),
            ..SettingsPatch::default()
        })),
    })
}

fn update_recovery_only_while_steamvr(
    page: &SettingsPage,
    enabled: bool,
) -> Result<SettingsChange, &'static str> {
    let mut next_values = page.values.clone();
    next_values.xsoverlay_recovery_only_while_steamvr = enabled;
    next_values.validate()?;
    let mut next_page = page.clone();
    next_page.values = next_values;
    next_page.last_error = None;
    Ok(SettingsChange {
        page: next_page,
        command: Some(SettingsCommand::SaveSettings(SettingsPatch {
            xsoverlay_recovery_only_while_steamvr: Some(enabled),
            ..SettingsPatch::default()
        })),
    })
}

fn update_auto_exit_with_vr(
    page: &SettingsPage,
    enabled: bool,
) -> Result<SettingsChange, &'static str> {
    let mut next_values = page.values.clone();
    next_values.auto_exit_with_vr = enabled;
    next_values.validate()?;
    let mut next_page = page.clone();
    next_page.values = next_values;
    next_page.last_error = None;
    Ok(SettingsChange {
        page: next_page,
        command: Some(SettingsCommand::SaveSettings(SettingsPatch {
            auto_exit_with_vr: Some(enabled),
            ..SettingsPatch::default()
        })),
    })
}

fn cycle_index(len: usize, current: usize, direction: StepDirection) -> usize {
    match direction {
        StepDirection::Increase => (current + 1) % len,
        StepDirection::Decrease => (current + len - 1) % len,
    }
}

fn round_step(value: f64) -> f64 {
    if value.is_finite() {
        schema::NumberSpec::round_step(value)
    } else {
        value
    }
}

// --- Dashboard input bridge (no rendering, no OpenVR DLL) ---

/// Rectangular hit-test region in overlay pixel coordinates (origin top-left).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl HitRect {
    pub fn contains(&self, position: [f32; 2]) -> bool {
        let [px, py] = position;
        px.is_finite()
            && py.is_finite()
            && self.width > 0.0
            && self.height > 0.0
            && px >= self.x
            && px < self.x + self.width
            && py >= self.y
            && py < self.y + self.height
    }
}

/// Interactive part within a setting row or tab bar hit region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitPart {
    Activate,
    Decrement,
    Increment,
    SelectTab(SettingsTab),
}

/// Mapping from a layout rectangle to a setting item and interactive part.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitRegion {
    pub item: SettingId,
    pub part: HitPart,
    pub rect: HitRect,
}

/// Pointer press tracking state for [`apply_dashboard_event`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DashboardInput {
    pressed: Option<(SettingId, HitPart)>,
}

/// Pure result of translating one [`DashboardEvent`] into focus/value/command state.
#[derive(Clone, Debug, PartialEq)]
pub struct DashboardOutcome {
    pub input: DashboardInput,
    pub page: SettingsPage,
    pub command: Option<SettingsCommand>,
    pub error: Option<&'static str>,
}

fn hit_test(
    page: &SettingsPage,
    regions: &[HitRegion],
    position: [f32; 2],
) -> Option<(SettingId, HitPart)> {
    regions
        .iter()
        .find(|region| page.is_item_visible(region.item) && region.rect.contains(position))
        .map(|region| (region.item, region.part))
}

/// Purely translate an input event from `dashboard.rs` into focus movement or setting operations.
pub fn apply_dashboard_event(
    input: &DashboardInput,
    page: &SettingsPage,
    regions: &[HitRegion],
    event: DashboardEvent,
) -> DashboardOutcome {
    let mut next_input = *input;
    match event {
        DashboardEvent::Move { position, .. } => {
            // Retain hover focus near the current item's edges to absorb beam jitter.
            const HOVER_SLOP: f32 = 6.0;
            let near_current = regions.iter().any(|region| {
                !matches!(region.part, HitPart::SelectTab(_))
                    && region.item == page.focused()
                    && HitRect {
                        x: region.rect.x - HOVER_SLOP,
                        y: region.rect.y - HOVER_SLOP,
                        width: region.rect.width + 2.0 * HOVER_SLOP,
                        height: region.rect.height + 2.0 * HOVER_SLOP,
                    }
                    .contains(position)
            });
            if near_current {
                return DashboardOutcome {
                    input: next_input,
                    page: page.clone(),
                    command: None,
                    error: None,
                };
            }
            let next_page = hit_test(page, regions, position)
                .filter(|(_, part)| !matches!(part, HitPart::SelectTab(_)))
                .and_then(|(item, _)| focus_item(page, item).ok())
                .unwrap_or_else(|| page.clone());
            DashboardOutcome {
                input: next_input,
                page: next_page,
                command: None,
                error: None,
            }
        }
        DashboardEvent::Down {
            position, button, ..
        } => {
            if button != PRIMARY_MOUSE_BUTTON {
                return DashboardOutcome {
                    input: next_input,
                    page: page.clone(),
                    command: None,
                    error: None,
                };
            }
            if let Some(hit) = hit_test(page, regions, position) {
                next_input.pressed = Some(hit);
                let next_page = if matches!(hit.1, HitPart::SelectTab(_)) {
                    page.clone()
                } else {
                    focus_item(page, hit.0).unwrap_or_else(|_| page.clone())
                };
                DashboardOutcome {
                    input: next_input,
                    page: next_page,
                    command: None,
                    error: None,
                }
            } else {
                next_input.pressed = None;
                DashboardOutcome {
                    input: next_input,
                    page: page.clone(),
                    command: None,
                    error: None,
                }
            }
        }
        DashboardEvent::Up {
            position, button, ..
        } => {
            if button != PRIMARY_MOUSE_BUTTON {
                return DashboardOutcome {
                    input: next_input,
                    page: page.clone(),
                    command: None,
                    error: None,
                };
            }
            let pressed = next_input.pressed.take();
            let hit = hit_test(page, regions, position);
            if let Some((item, part)) = hit {
                if pressed == Some((item, part)) {
                    if let HitPart::SelectTab(tab) = part {
                        return DashboardOutcome {
                            input: next_input,
                            page: select_tab(page, tab),
                            command: None,
                            error: None,
                        };
                    }
                    let result = match part {
                        HitPart::Activate => activate_setting(page, item),
                        HitPart::Increment => step_setting(page, item, StepDirection::Increase),
                        HitPart::Decrement => step_setting(page, item, StepDirection::Decrease),
                        HitPart::SelectTab(_) => unreachable!(),
                    };
                    return outcome_from_result(next_input, page, result);
                }
                let next_page = if matches!(part, HitPart::SelectTab(_)) {
                    page.clone()
                } else {
                    focus_item(page, item).unwrap_or_else(|_| page.clone())
                };
                return DashboardOutcome {
                    input: next_input,
                    page: next_page,
                    command: None,
                    error: None,
                };
            }
            DashboardOutcome {
                input: next_input,
                page: page.clone(),
                command: None,
                error: None,
            }
        }
        DashboardEvent::Scroll {
            delta: [dx, dy], ..
        } => {
            if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
                return DashboardOutcome {
                    input: next_input,
                    page: page.clone(),
                    command: None,
                    error: None,
                };
            }
            if dy.abs() >= dx.abs() {
                let direction = if dy < 0.0 {
                    FocusDirection::Next
                } else {
                    FocusDirection::Previous
                };
                DashboardOutcome {
                    input: next_input,
                    page: move_focus(page, direction),
                    command: None,
                    error: None,
                }
            } else {
                let direction = if dx > 0.0 {
                    StepDirection::Increase
                } else {
                    StepDirection::Decrease
                };
                outcome_from_result(next_input, page, step_focused(page, direction))
            }
        }
        DashboardEvent::FocusLost => {
            next_input.pressed = None;
            DashboardOutcome {
                input: next_input,
                page: page.clone(),
                command: None,
                error: None,
            }
        }
        DashboardEvent::Shown
        | DashboardEvent::Hidden
        | DashboardEvent::Activated
        | DashboardEvent::Deactivated => DashboardOutcome {
            input: next_input,
            page: page.clone(),
            command: None,
            error: None,
        },
    }
}

/// Poll all pending events from a [`DashboardEventSource`] (`OpenVrDashboard` or fake)
/// and collect the resulting page state and commands.
pub fn poll_dashboard_input(
    source: &mut impl DashboardEventSource,
    input: &mut DashboardInput,
    page: &SettingsPage,
    regions: &[HitRegion],
) -> (SettingsPage, Vec<SettingsCommand>) {
    let mut current_page = page.clone();
    let mut commands = Vec::new();
    source.poll_dashboard_events(|event| {
        let outcome = apply_dashboard_event(input, &current_page, regions, event);
        *input = outcome.input;
        current_page = outcome.page;
        if let Some(command) = outcome.command {
            commands.push(command);
        }
    });
    (current_page, commands)
}

fn outcome_from_result(
    input: DashboardInput,
    previous: &SettingsPage,
    result: Result<SettingsChange, &'static str>,
) -> DashboardOutcome {
    match result {
        Ok(change) => DashboardOutcome {
            input,
            page: change.page,
            command: change.command,
            error: None,
        },
        Err(error) => {
            let mut next_page = previous.clone();
            next_page.last_error = Some(error.into());
            DashboardOutcome {
                input,
                page: next_page,
                command: None,
                error: Some(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashSet;

    fn default_page() -> SettingsPage {
        SettingsPage::from_config(&Config::default())
    }

    #[test]
    fn boundary_jitter_does_not_toggle_focus_repeatedly() {
        let regions = [
            HitRegion {
                item: SettingId::OverlayX,
                part: HitPart::Activate,
                rect: HitRect {
                    x: 0.0,
                    y: 0.0,
                    width: 100.0,
                    height: 100.0,
                },
            },
            HitRegion {
                item: SettingId::OverlayY,
                part: HitPart::Activate,
                rect: HitRect {
                    x: 100.0,
                    y: 0.0,
                    width: 100.0,
                    height: 100.0,
                },
            },
        ];
        let mut page = focus_item(&default_page(), SettingId::OverlayX).unwrap();
        let mut input = DashboardInput::default();
        let mut switches = 0;
        for x in [99.0, 101.0, 99.0, 101.0, 99.0, 101.0] {
            let previous = page.focused();
            let result = apply_dashboard_event(
                &input,
                &page,
                &regions,
                DashboardEvent::Move {
                    position: [x, 50.0],
                    cursor: 0,
                },
            );
            input = result.input;
            page = result.page;
            switches += usize::from(previous != page.focused());
        }
        println!("focus switches: {switches}");
        assert_eq!(switches, 0);
        let click = apply_dashboard_event(
            &input,
            &page,
            &regions,
            DashboardEvent::Down {
                position: [101.0, 50.0],
                button: PRIMARY_MOUSE_BUTTON,
                cursor: 0,
            },
        );
        assert_eq!(click.page.focused(), SettingId::OverlayY);
        let result = apply_dashboard_event(
            &input,
            &page,
            &regions,
            DashboardEvent::Move {
                position: [108.0, 50.0],
                cursor: 0,
            },
        );
        assert_eq!(result.page.focused(), SettingId::OverlayY);
    }

    #[derive(Default)]
    struct FakeHost {
        commands: RefCell<Vec<SettingsCommand>>,
    }

    impl SettingsHost for FakeHost {
        type View = usize;

        fn execute_command(&self, command: SettingsCommand) -> Result<Self::View, String> {
            let mut commands = self.commands.borrow_mut();
            commands.push(command);
            Ok(commands.len())
        }
    }

    struct FakeDashboardSource {
        events: Vec<DashboardEvent>,
    }

    impl DashboardEventSource for FakeDashboardSource {
        fn poll_dashboard_events(&mut self, mut on_event: impl FnMut(DashboardEvent)) {
            for event in self.events.drain(..) {
                on_event(event);
            }
        }
    }

    #[test]
    fn vr_page_exposes_distance_and_matches_desktop_labels() {
        assert_eq!(SettingId::OverlayMode.spec().label, "通知の表示方式");
        assert_eq!(
            SettingId::NotificationTimeout.spec().label,
            "通知の表示時間"
        );
        assert!(
            SettingId::ALL.iter().any(|id| id.spec().label == "距離"),
            "VR settings page is missing overlay_distance_m (距離)"
        );
        // Every VR-editable item in the Core schema must exist on the VR page with identical
        // label, description, step, and unit.
        for key in schema::SettingKey::ALL {
            let schema_spec = schema::spec(key);
            if matches!(schema_spec.vr, schema::VrAccess::DesktopOnly(_)) {
                continue;
            }
            let vr_id = SettingId::ALL
                .into_iter()
                .find(|id| id.schema_key() == Some(key))
                .unwrap_or_else(|| panic!("VR settings page is missing schema key {key:?}"));
            let vr_spec = vr_id.spec();
            assert_eq!(vr_spec.label, schema_spec.label);
            assert_eq!(vr_spec.description, schema_spec.description);
            if let Some(number) = schema_spec.number() {
                assert_eq!(vr_spec.kind, SettingKind::Stepper);
                assert_eq!(vr_spec.step, Some(number.step));
                assert_eq!(vr_spec.unit, number.unit);
            } else if schema_spec.choices().is_some() {
                assert_eq!(vr_spec.kind, SettingKind::Choice);
            }
        }
    }

    #[test]
    fn item_list_is_complete_and_unique() {
        let expected = [
            SettingId::NotificationSoundOnly,
            SettingId::NotificationTimeout,
            SettingId::NotificationVolume,
            SettingId::MaxTitleLength,
            SettingId::MaxContentLength,
            SettingId::TestNotification,
            SettingId::ResetDefaults,
            SettingId::OverlayMode,
            SettingId::PreviewOverlay,
            SettingId::OverlayAnchor,
            SettingId::OverlayX,
            SettingId::OverlayY,
            SettingId::OverlayZ,
            SettingId::OverlayDistance,
            SettingId::OverlayWidth,
            SettingId::OverlayScale,
            SettingId::OverlayRotation,
            SettingId::OverlayOpacity,
            SettingId::RecoveryEnabled,
            SettingId::RecoveryOnlyWhileSteamVr,
            SettingId::RecoveryDelaySecs,
            SettingId::RecoveryMaxRestarts,
            SettingId::AutoExitWithVr,
            SettingId::RecoveryPauseToggle,
            SettingId::RecoveryRestart,
        ];
        assert_eq!(SettingId::ALL, expected);
        let unique: HashSet<_> = SettingId::ALL.into_iter().collect();
        assert_eq!(unique.len(), expected.len());
        for id in SettingId::ALL {
            let spec = id.spec();
            assert_eq!(spec.id, id);
            assert!(!spec.label.is_empty());
            assert!(!spec.description.is_empty());
            assert_eq!(spec.step.is_some(), spec.kind == SettingKind::Stepper);
        }

        let page = default_page();
        assert_eq!(page.visible_items().as_slice(), &SettingId::ALL);
    }

    #[test]
    fn dashboard_preview_click_reaches_host() {
        let page = select_tab(&default_page(), SettingsTab::Overlay);
        let regions = overlay_render::dashboard_hit_regions(&page);
        let region = regions
            .iter()
            .find(|region| {
                region.item == SettingId::PreviewOverlay && region.part == HitPart::Activate
            })
            .expect("preview button must have a dashboard hit region");
        let position = [
            region.rect.x + region.rect.width / 2.0,
            region.rect.y + region.rect.height / 2.0,
        ];
        let mut source = FakeDashboardSource {
            events: vec![
                DashboardEvent::Down {
                    position,
                    button: PRIMARY_MOUSE_BUTTON,
                    cursor: 0,
                },
                DashboardEvent::Up {
                    position,
                    button: PRIMARY_MOUSE_BUTTON,
                    cursor: 0,
                },
            ],
        };
        let (page, commands) =
            poll_dashboard_input(&mut source, &mut DashboardInput::default(), &page, &regions);
        assert_eq!(commands, vec![SettingsCommand::PreviewOverlay]);
        let host = FakeHost::default();
        dispatch_page_command(&host, &page, commands.into_iter().next().unwrap()).unwrap();
        assert_eq!(
            host.commands.borrow().as_slice(),
            &[SettingsCommand::PreviewOverlay]
        );
    }

    #[test]
    fn focus_wraps_around_in_both_directions() {
        let mut page = default_page();
        let visible = page.visible_items();
        assert_eq!(page.focused(), visible[0]);

        // Walk forward through every visible item and wrap to the first.
        for expected in visible.iter().skip(1).chain(std::iter::once(&visible[0])) {
            page = move_focus(&page, FocusDirection::Next);
            assert_eq!(page.focused(), *expected);
        }

        // Walk backward from first -> last -> ... -> first.
        for expected in visible.iter().rev() {
            page = move_focus(&page, FocusDirection::Previous);
            assert_eq!(page.focused(), *expected);
        }
    }

    #[test]
    fn move_focus_handles_empty_and_single_item_lists_without_panicking() {
        let page = default_page();
        assert_eq!(move_focus_in(&page, &[], FocusDirection::Next), page);
        assert_eq!(move_focus_in(&page, &[], FocusDirection::Previous), page);

        let single = [SettingId::OverlayMode];
        assert_eq!(
            move_focus_in(&page, &single, FocusDirection::Next).focused(),
            SettingId::OverlayMode
        );
        assert_eq!(
            move_focus_in(&page, &single, FocusDirection::Previous).focused(),
            SettingId::OverlayMode
        );
    }

    #[test]
    fn numeric_steppers_reach_exact_bounds_and_reject_out_of_range_via_core_validation() {
        let cases: [(SettingId, f64, f64, &str); 9] = [
            (SettingId::OverlayX, -2.0, 2.0, "OVERLAY_X"),
            (SettingId::OverlayY, -2.0, 2.0, "OVERLAY_Y"),
            (SettingId::OverlayZ, -2.0, 2.0, "OVERLAY_Z"),
            (SettingId::OverlayDistance, 0.5, 3.0, "OVERLAY_DISTANCE_M"),
            (SettingId::OverlayWidth, 0.1, 1.0, "OVERLAY_WIDTH_M"),
            (SettingId::OverlayScale, 0.5, 2.0, "OVERLAY_SCALE"),
            (
                SettingId::OverlayRotation,
                -180.0,
                180.0,
                "OVERLAY_ROTATION_DEG",
            ),
            (SettingId::OverlayOpacity, 0.1, 1.0, "OVERLAY_OPACITY"),
            (
                SettingId::NotificationTimeout,
                1.0,
                30.0,
                "NOTIFICATION_TIMEOUT",
            ),
        ];

        for (item, min, max, key) in cases {
            let step = item.spec().step.unwrap();
            let base = default_page();

            // Stepping down from min + step reaches exact min; stepping again rejects.
            let near_min = set_numeric_setting(&base, item, round_step(min + step))
                .unwrap()
                .page;
            let at_min = step_setting(&near_min, item, StepDirection::Decrease).unwrap();
            assert_eq!(at_min.page.value_of(item), SettingValue::Number(min));
            assert!(matches!(
                at_min.command,
                Some(SettingsCommand::SaveSettings(_))
            ));
            let below_err = step_setting(&at_min.page, item, StepDirection::Decrease).unwrap_err();
            assert!(below_err.contains(key), "{item:?}: {below_err}");

            // Stepping up from max - step reaches exact max; stepping again rejects.
            let near_max = set_numeric_setting(&base, item, round_step(max - step))
                .unwrap()
                .page;
            let at_max = step_setting(&near_max, item, StepDirection::Increase).unwrap();
            assert_eq!(at_max.page.value_of(item), SettingValue::Number(max));
            assert!(matches!(
                at_max.command,
                Some(SettingsCommand::SaveSettings(_))
            ));
            let above_err = step_setting(&at_max.page, item, StepDirection::Increase).unwrap_err();
            assert!(above_err.contains(key), "{item:?}: {above_err}");

            // Direct invalid values (out-of-range and non-finite) are rejected with Core error strings.
            for invalid in [
                min - 0.001,
                max + 0.001,
                f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ] {
                let err = set_numeric_setting(&base, item, invalid).unwrap_err();
                assert!(err.contains(key), "{item:?} ({invalid}): {err}");
            }
        }
    }

    #[test]
    fn repeated_stepping_from_default_reaches_bounds_without_float_drift() {
        let mut page = default_page();
        // overlay_x starts at 0.0, step 0.05 -> 40 steps to 2.0, then 41st fails.
        for _ in 0..40 {
            page = step_setting(&page, SettingId::OverlayX, StepDirection::Increase)
                .unwrap()
                .page;
        }
        assert_eq!(
            page.value_of(SettingId::OverlayX),
            SettingValue::Number(2.0)
        );
        assert!(step_setting(&page, SettingId::OverlayX, StepDirection::Increase).is_err());

        // overlay_width_m starts at 0.6, step 0.05 -> 10 steps down to 0.1, then 11th fails.
        let mut width_page = default_page();
        for _ in 0..10 {
            width_page = step_setting(
                &width_page,
                SettingId::OverlayWidth,
                StepDirection::Decrease,
            )
            .unwrap()
            .page;
        }
        assert_eq!(
            width_page.value_of(SettingId::OverlayWidth),
            SettingValue::Number(0.1)
        );
        assert!(step_setting(
            &width_page,
            SettingId::OverlayWidth,
            StepDirection::Decrease
        )
        .is_err());
    }

    #[test]
    fn out_of_range_error_matches_existing_config_and_placement_validators() {
        let base = default_page();
        let page_err = set_numeric_setting(&base, SettingId::OverlayOpacity, 0.05).unwrap_err();
        let cfg = Config {
            overlay_opacity: 0.05,
            ..Config::default()
        };
        let placement_err = overlay_placement(&cfg, Some(0), Some(0)).unwrap_err();
        assert_eq!(page_err, placement_err);

        let timeout_err =
            set_numeric_setting(&base, SettingId::NotificationTimeout, 0.5).unwrap_err();
        let cfg = Config {
            notification_timeout: 0.5,
            ..Config::default()
        };
        assert_eq!(
            timeout_err,
            cfg.validate_notification_timeout().unwrap_err()
        );

        for action in [
            SettingId::RecoveryPauseToggle,
            SettingId::RecoveryRestart,
            SettingId::TestNotification,
            SettingId::ResetDefaults,
        ] {
            assert_eq!(
                step_setting(&base, action, StepDirection::Increase).unwrap_err(),
                NON_STEPPABLE_ITEM
            );
        }
    }

    #[test]
    fn overlay_mode_cycles_all_four_modes_in_both_directions_and_activation() {
        let order = [
            OverlayMode::Xsoverlay,
            OverlayMode::Auto,
            OverlayMode::Native,
            OverlayMode::Disabled,
        ];
        for (start_index, initial) in order.iter().copied().enumerate() {
            for direction in [StepDirection::Increase, StepDirection::Decrease] {
                let mut page = default_page();
                page.values.overlay_mode = initial;
                let mut index = start_index;
                for _ in 0..8 {
                    let change = step_setting(&page, SettingId::OverlayMode, direction).unwrap();
                    index = match direction {
                        StepDirection::Increase => (index + 1) % order.len(),
                        StepDirection::Decrease => (index + order.len() - 1) % order.len(),
                    };
                    let expected = order[index];
                    assert_eq!(change.page.values.overlay_mode, expected);
                    assert_eq!(
                        change.command,
                        Some(SettingsCommand::SaveSettings(SettingsPatch {
                            overlay_mode: Some(expected),
                            ..SettingsPatch::default()
                        }))
                    );
                    page = change.page;
                }
            }
            let mut page = default_page();
            page.values.overlay_mode = initial;
            let mut index = start_index;
            for _ in 0..8 {
                let change = activate_setting(&page, SettingId::OverlayMode).unwrap();
                index = (index + 1) % order.len();
                let expected = order[index];
                assert_eq!(change.page.values.overlay_mode, expected);
                assert_eq!(
                    change.command,
                    Some(SettingsCommand::SaveSettings(SettingsPatch {
                        overlay_mode: Some(expected),
                        ..SettingsPatch::default()
                    }))
                );
                page = change.page;
            }
        }
    }

    #[test]
    fn overlay_mode_consolidates_native_overlay_toggle_without_redundant_item() {
        let page = select_tab(&default_page(), SettingsTab::Overlay);
        assert_eq!(page.focused(), SettingId::OverlayMode);
        assert!(page
            .visible_items()
            .into_iter()
            .all(|item| item.spec().label != "独自オーバーレイ"));
        assert_eq!(
            page.value_of(SettingId::OverlayMode),
            SettingValue::OverlayMode(OverlayMode::Xsoverlay)
        );
    }

    #[test]
    fn reset_preserves_each_overlay_mode_and_resets_other_values() {
        for mode in [
            OverlayMode::Auto,
            OverlayMode::Native,
            OverlayMode::Xsoverlay,
            OverlayMode::Disabled,
        ] {
            let mut page = default_page();
            page.values.overlay_mode = mode;
            page.values.overlay_x = 0.5;
            page.values.overlay_opacity = 0.5;
            page.values.notification_timeout = 15.0;
            page.values.xsoverlay_recovery = true;
            let mut expected = SettingsValues::defaults();
            expected.overlay_mode = mode;
            let change = activate_setting(&page, SettingId::ResetDefaults).unwrap();
            assert_eq!(change.page.values, expected);
            assert_eq!(
                change.command,
                Some(SettingsCommand::SaveSettings(SettingsPatch::from_values(
                    &expected
                )))
            );
        }
    }

    #[test]
    fn button_and_toggle_operations_dispatch_to_existing_host_command_path() {
        let host = FakeHost::default();
        let mut page = default_page();

        // Mode choice cycles across all four OverlayMode variants starting from Xsoverlay.
        for expected in [
            OverlayMode::Auto,
            OverlayMode::Native,
            OverlayMode::Disabled,
            OverlayMode::Xsoverlay,
        ] {
            let change = activate_setting(&page, SettingId::OverlayMode).unwrap();
            assert_eq!(change.page.values.overlay_mode, expected);
            dispatch_command(&host, change.command.unwrap()).unwrap();
            page = change.page;
        }

        // Anchor choice cycles across all four OverlayAnchor variants.
        for expected in [
            OverlayAnchor::Left,
            OverlayAnchor::Right,
            OverlayAnchor::World,
            OverlayAnchor::Hmd,
        ] {
            let change = activate_setting(&page, SettingId::OverlayAnchor).unwrap();
            assert_eq!(change.page.values.overlay_anchor, expected);
            dispatch_command(&host, change.command.unwrap()).unwrap();
            page = change.page;
        }

        // XSOverlay recovery ON, Pause, Resume (when Paused and Exhausted), Manual Restart.
        let change = activate_setting(&page, SettingId::RecoveryEnabled).unwrap();
        assert!(change.page.values.xsoverlay_recovery);
        dispatch_command(&host, change.command.unwrap()).unwrap();
        page = change.page;

        let pause = activate_setting(&page, SettingId::RecoveryPauseToggle).unwrap();
        dispatch_command(&host, pause.command.unwrap()).unwrap();

        page.recovery_status.state = RecoveryState::Paused;
        let resume = activate_setting(&page, SettingId::RecoveryPauseToggle).unwrap();
        dispatch_command(&host, resume.command.unwrap()).unwrap();

        page.recovery_status.state = RecoveryState::Exhausted;
        let resume_exhausted = activate_setting(&page, SettingId::RecoveryPauseToggle).unwrap();
        dispatch_command(&host, resume_exhausted.command.unwrap()).unwrap();

        let restart = activate_setting(&page, SettingId::RecoveryRestart).unwrap();
        dispatch_command(&host, restart.command.unwrap()).unwrap();

        // Test notification.
        let test = activate_setting(&page, SettingId::TestNotification).unwrap();
        dispatch_command(&host, test.command.unwrap()).unwrap();

        let recorded = host.commands.borrow();
        assert_eq!(
            recorded.as_slice(),
            &[
                SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_mode: Some(OverlayMode::Auto),
                    ..SettingsPatch::default()
                }),
                SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_mode: Some(OverlayMode::Native),
                    ..SettingsPatch::default()
                }),
                SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_mode: Some(OverlayMode::Disabled),
                    ..SettingsPatch::default()
                }),
                SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_mode: Some(OverlayMode::Xsoverlay),
                    ..SettingsPatch::default()
                }),
                SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_anchor: Some(OverlayAnchor::Left),
                    ..SettingsPatch::default()
                }),
                SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_anchor: Some(OverlayAnchor::Right),
                    ..SettingsPatch::default()
                }),
                SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_anchor: Some(OverlayAnchor::World),
                    ..SettingsPatch::default()
                }),
                SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_anchor: Some(OverlayAnchor::Hmd),
                    ..SettingsPatch::default()
                }),
                SettingsCommand::SaveSettings(SettingsPatch {
                    xsoverlay_recovery: Some(true),
                    ..SettingsPatch::default()
                }),
                SettingsCommand::PauseRecovery,
                SettingsCommand::ResumeRecovery,
                SettingsCommand::ResumeRecovery,
                SettingsCommand::RestartXsOverlay,
                SettingsCommand::TestNotification,
            ]
        );
    }

    #[test]
    fn reset_defaults_restores_all_vr_settings_and_emits_full_default_patch() {
        let custom = Config {
            overlay_mode: OverlayMode::Native,
            overlay_anchor: OverlayAnchor::World,
            overlay_x: 0.75,
            overlay_y: -0.5,
            overlay_z: 0.25,
            overlay_width_m: 0.8,
            overlay_scale: 1.5,
            overlay_rotation_deg: 45.0,
            overlay_opacity: 0.6,
            overlay_distance_m: 2.2,
            notification_timeout: 15.0,
            xsoverlay_recovery: true,
            ..Config::default()
        };
        let page = SettingsPage::from_config(&custom);
        let reset = activate_setting(&page, SettingId::ResetDefaults).unwrap();
        let mut expected_defaults = SettingsValues::defaults();
        expected_defaults.overlay_mode = custom.overlay_mode;
        assert_eq!(reset.page.values, expected_defaults);
        assert_eq!(
            reset.command,
            Some(SettingsCommand::SaveSettings(SettingsPatch::from_values(
                &expected_defaults
            )))
        );
    }

    #[test]
    fn dashboard_events_translate_to_focus_steps_actions_and_cancel_on_focus_lost() {
        let regions = [
            HitRegion {
                item: SettingId::OverlayX,
                part: HitPart::Decrement,
                rect: HitRect {
                    x: 100.0,
                    y: 200.0,
                    width: 64.0,
                    height: 64.0,
                },
            },
            HitRegion {
                item: SettingId::OverlayX,
                part: HitPart::Increment,
                rect: HitRect {
                    x: 200.0,
                    y: 200.0,
                    width: 64.0,
                    height: 64.0,
                },
            },
            HitRegion {
                item: SettingId::TestNotification,
                part: HitPart::Activate,
                rect: HitRect {
                    x: 100.0,
                    y: 300.0,
                    width: 240.0,
                    height: 72.0,
                },
            },
        ];

        let mut source = FakeDashboardSource {
            events: vec![
                // Hover focuses OverlayX.
                DashboardEvent::Move {
                    position: [220.0, 220.0],
                    cursor: 0,
                },
                // Left-click Increment steps OverlayX by +0.05.
                DashboardEvent::Down {
                    position: [220.0, 220.0],
                    button: PRIMARY_MOUSE_BUTTON,
                    cursor: 0,
                },
                DashboardEvent::Up {
                    position: [220.0, 220.0],
                    button: PRIMARY_MOUSE_BUTTON,
                    cursor: 0,
                },
                // FocusLost cancels an in-progress press on TestNotification.
                DashboardEvent::Down {
                    position: [150.0, 330.0],
                    button: PRIMARY_MOUSE_BUTTON,
                    cursor: 0,
                },
                DashboardEvent::FocusLost,
                DashboardEvent::Up {
                    position: [150.0, 330.0],
                    button: PRIMARY_MOUSE_BUTTON,
                    cursor: 0,
                },
                // Complete click on TestNotification triggers TestNotification command.
                DashboardEvent::Down {
                    position: [150.0, 330.0],
                    button: PRIMARY_MOUSE_BUTTON,
                    cursor: 0,
                },
                DashboardEvent::Up {
                    position: [150.0, 330.0],
                    button: PRIMARY_MOUSE_BUTTON,
                    cursor: 0,
                },
                // Vertical scroll down moves focus from TestNotification to ResetDefaults.
                DashboardEvent::Scroll {
                    delta: [0.0, -1.0],
                    cursor: 0,
                },
            ],
        };

        let mut input = DashboardInput::default();
        let (page, commands) =
            poll_dashboard_input(&mut source, &mut input, &default_page(), &regions);

        assert_eq!(page.values.overlay_x, 0.05);
        assert_eq!(page.focused(), SettingId::ResetDefaults);
        assert_eq!(
            commands,
            vec![
                SettingsCommand::SaveSettings(SettingsPatch {
                    overlay_x: Some(0.05),
                    ..SettingsPatch::default()
                }),
                SettingsCommand::TestNotification,
            ]
        );

        // Horizontal scroll steps the focused numeric item, and boundary failure sets last_error.
        let at_max = set_numeric_setting(&default_page(), SettingId::OverlayX, 2.0)
            .unwrap()
            .page;
        let outcome = apply_dashboard_event(
            &DashboardInput::default(),
            &at_max,
            &regions,
            DashboardEvent::Scroll {
                delta: [1.0, 0.0],
                cursor: 0,
            },
        );
        assert_eq!(outcome.page.values.overlay_x, 2.0);
        assert!(outcome.command.is_none());
        assert!(outcome.error.unwrap().contains("OVERLAY_X"));
        assert_eq!(outcome.page.last_error.as_deref(), outcome.error);
    }

    #[test]
    fn conflict_detection_catches_other_path_saves_and_unsaved_edits() {
        let base = SettingsValues::defaults();

        // 1. VR saved timeout = 8.0 and overlay_x = 0.5 after Desktop captured `base`.
        //    Desktop edited timeout = 10.0, did NOT edit overlay_x (still 0.0 in its full form patch),
        //    and also enabled recovery = true.
        let mut current_saved = base.clone();
        current_saved.notification_timeout = 8.0;
        current_saved.overlay_x = 0.5;

        let desktop_patch = SettingsPatch {
            notification_timeout: Some(10.0),
            overlay_x: Some(0.0), // untouched on Desktop (matches base)
            xsoverlay_recovery: Some(true),
            ..SettingsPatch::default()
        };

        let report = resolve_save_conflicts(
            EditSource::Desktop,
            &base,
            &current_saved,
            &desktop_patch,
            None,
        );
        // Conflict on NotificationTimeout only; untouched overlay_x is omitted to preserve VR's 0.5.
        assert_eq!(
            report.conflicts,
            vec![FieldConflict {
                field: SharedSetting::NotificationTimeout,
                other_source: EditSource::Vr,
                kind: ConflictKind::SavedByOtherPath,
            }]
        );
        assert_eq!(report.effective_patch.notification_timeout, Some(10.0));
        assert_eq!(report.effective_patch.overlay_x, None);
        assert_eq!(report.effective_patch.xsoverlay_recovery, Some(true));
        let warning = report.warning_message().unwrap();
        assert!(warning.contains("VR 側"));
        assert!(warning.contains("表示時間"));

        let mut merged = current_saved.clone();
        report.effective_patch.apply_to_values(&mut merged);
        assert_eq!(merged.notification_timeout, 10.0);
        assert_eq!(merged.overlay_x, 0.5);
        assert!(merged.xsoverlay_recovery);

        // 2. Desktop has unsaved edit timeout = 12.0; VR saves timeout = 7.0.
        let desktop_unsaved = SettingsPatch {
            notification_timeout: Some(12.0),
            ..SettingsPatch::default()
        };
        let vr_patch = SettingsPatch {
            notification_timeout: Some(7.0),
            ..SettingsPatch::default()
        };
        let report = resolve_save_conflicts(
            EditSource::Vr,
            &base,
            &base,
            &vr_patch,
            Some(&desktop_unsaved),
        );
        assert_eq!(
            report.conflicts,
            vec![FieldConflict {
                field: SharedSetting::NotificationTimeout,
                other_source: EditSource::Desktop,
                kind: ConflictKind::UnsavedEditInOtherPath,
            }]
        );
        assert_eq!(report.effective_patch.notification_timeout, Some(7.0));
        let warning = report.warning_message().unwrap();
        assert!(warning.contains("デスクトップ側"));
        assert!(warning.contains("表示時間"));

        // 3. Same value edited on both sides is NOT a conflict.
        let same_patch = SettingsPatch {
            notification_timeout: Some(8.0),
            ..SettingsPatch::default()
        };
        let no_conflict = resolve_save_conflicts(
            EditSource::Desktop,
            &base,
            &current_saved,
            &same_patch,
            Some(&same_patch),
        );
        assert!(!no_conflict.has_conflicts());
        assert!(no_conflict.warning_message().is_none());
    }

    #[test]
    fn page_tracks_unsaved_vr_edits_and_passes_base_on_save_dispatch() {
        #[derive(Default)]
        struct BaseRecordingHost {
            saved: RefCell<Vec<(SettingsValues, SettingsPatch)>>,
        }
        impl SettingsHost for BaseRecordingHost {
            type View = ();
            fn execute_command(&self, _command: SettingsCommand) -> Result<Self::View, String> {
                Ok(())
            }
            fn save_settings_with_base(
                &self,
                base: &SettingsValues,
                patch: SettingsPatch,
            ) -> Result<Self::View, String> {
                self.saved.borrow_mut().push((base.clone(), patch));
                Ok(())
            }
        }

        let initial = default_page();
        assert!(!initial.is_dirty());
        assert!(initial.unsaved_patch_if_dirty().is_none());

        let edited = step_setting(&initial, SettingId::OverlayX, StepDirection::Increase).unwrap();
        assert!(edited.page.is_dirty());
        assert_eq!(edited.page.saved_values().overlay_x, 0.0);
        assert_eq!(
            edited.page.unsaved_patch(),
            SettingsPatch {
                overlay_x: Some(0.05),
                ..SettingsPatch::default()
            }
        );

        let host = BaseRecordingHost::default();
        dispatch_page_command(&host, &edited.page, edited.command.unwrap()).unwrap();
        let saved = host.saved.borrow();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].0, SettingsValues::defaults());
        assert_eq!(
            saved[0].1,
            SettingsPatch {
                overlay_x: Some(0.05),
                ..SettingsPatch::default()
            }
        );

        let discarded = edited.page.discard_unsaved();
        assert!(!discarded.is_dirty());
        assert_eq!(discarded.values, SettingsValues::defaults());

        let synced = edited.page.with_saved_snapshot(
            3,
            edited.page.values.clone(),
            edited.page.recovery_status,
            Some("warning".into()),
        );
        assert!(!synced.is_dirty());
        assert_eq!(synced.saved_revision(), 3);
        assert_eq!(synced.last_warning.as_deref(), Some("warning"));
    }

    #[test]
    fn test_notification_invokes_existing_notification_path_and_propagates_errors() {
        #[derive(Default)]
        struct FakeNotificationSink {
            sent: RefCell<Vec<TestNotificationRequest>>,
            fail_with: RefCell<Option<String>>,
        }
        impl TestNotificationSink for FakeNotificationSink {
            fn send_test_notification(
                &self,
                request: &TestNotificationRequest,
            ) -> Result<(), String> {
                self.sent.borrow_mut().push(request.clone());
                if let Some(error) = self.fail_with.borrow().clone() {
                    return Err(error);
                }
                Ok(())
            }
        }

        let sink = FakeNotificationSink::default();
        let mut page = default_page();
        page.values.notification_timeout = 7.0;

        let updated = trigger_test_notification(&page, "default", 0.6, false, &sink).unwrap();
        assert_eq!(updated.focused(), SettingId::TestNotification);
        assert_eq!(
            sink.sent.borrow().as_slice(),
            &[TestNotificationRequest {
                title: TEST_NOTIFICATION_TITLE.into(),
                content: TEST_NOTIFICATION_BODY.into(),
                sound_path: "default".into(),
                volume: 0.6,
                duration: 7.0,
            }]
        );

        // Delivery failure propagates as Err.
        *sink.fail_with.borrow_mut() = Some("overlay disconnected".into());
        assert_eq!(
            trigger_test_notification(&page, "default", 0.6, false, &sink).unwrap_err(),
            "overlay disconnected"
        );
        *sink.fail_with.borrow_mut() = None;

        // Disabled overlay rejects without calling the sink.
        let count_before = sink.sent.borrow().len();
        page.values.overlay_mode = OverlayMode::Disabled;
        assert!(trigger_test_notification(&page, "default", 0.6, false, &sink).is_err());
        assert_eq!(sink.sent.borrow().len(), count_before);

        // Sound-only with muted audio rejects without calling the sink.
        page.values.overlay_mode = OverlayMode::Xsoverlay;
        assert!(trigger_test_notification(&page, "", 0.0, true, &sink).is_err());
        assert_eq!(sink.sent.borrow().len(), count_before);

        // Existing XsOverlaySender implements TestNotificationSink directly.
        let (sender, mut rx, connected) = super::super::create_xsoverlay_channel(
            reqwest::Client::new(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        // Disconnected sender returns an error.
        assert!(trigger_test_notification(&page, "default", 0.5, false, &sender).is_err());
        // Connected sender queues onto the existing notification channel.
        connected.store(true, std::sync::atomic::Ordering::SeqCst);
        trigger_test_notification(&page, "default", 0.5, false, &sender).unwrap();
        let queued = rx.try_recv().unwrap();
        assert_eq!(queued.title, TEST_NOTIFICATION_TITLE);
        assert_eq!(queued.content, TEST_NOTIFICATION_BODY);
    }

    #[test]
    fn overlay_preview_uses_existing_placement_and_is_noop_when_disabled() {
        #[derive(Default)]
        struct FakePreviewDisplay {
            controllers: (Option<u32>, Option<u32>),
            shown: Vec<(OverlayPlacement, String, String)>,
            hides: usize,
            fail_show: Option<String>,
            fail_hide: Option<String>,
        }
        impl OverlayPreviewDisplay for FakePreviewDisplay {
            fn controller_indices(&self) -> (Option<u32>, Option<u32>) {
                self.controllers
            }
            fn show_preview(
                &mut self,
                placement: OverlayPlacement,
                title: &str,
                body: &str,
            ) -> Result<(), String> {
                if let Some(error) = &self.fail_show {
                    return Err(error.clone());
                }
                self.shown.push((placement, title.into(), body.into()));
                Ok(())
            }
            fn hide_preview(&mut self) -> Result<(), String> {
                if let Some(error) = &self.fail_hide {
                    return Err(error.clone());
                }
                self.hides += 1;
                Ok(())
            }
        }

        // Disabled and Xsoverlay modes, plus sound-only mode, perform zero display calls.
        let mut display = FakePreviewDisplay {
            controllers: (Some(3), Some(4)),
            ..FakePreviewDisplay::default()
        };
        for (mode, sound_only) in [
            (OverlayMode::Disabled, false),
            (OverlayMode::Xsoverlay, false),
            (OverlayMode::Native, true),
            (OverlayMode::Auto, true),
        ] {
            let mut page = default_page();
            page.values.overlay_mode = mode;
            assert_eq!(page.preview_command(sound_only), None);
            assert_eq!(
                preview_overlay(&page, sound_only, &mut display).unwrap(),
                PreviewOutcome::Disabled
            );
        }
        assert!(display.shown.is_empty());
        assert_eq!(display.hides, 0);

        // Native mode computes placement via existing overlay_placement() and displays preview.
        let mut page = default_page();
        page.values.overlay_mode = OverlayMode::Native;
        page.values.overlay_anchor = OverlayAnchor::Left;
        page.values.overlay_x = 0.25;
        page.values.overlay_opacity = 0.75;
        assert_eq!(
            page.preview_command(false),
            Some(SettingsCommand::PreviewOverlay)
        );
        let mut expected_cfg = Config::default();
        page.values.apply_to_config(&mut expected_cfg);
        let expected_placement = overlay_placement(&expected_cfg, Some(3), Some(4))
            .unwrap()
            .unwrap();

        let outcome = preview_overlay(&page, false, &mut display).unwrap();
        assert_eq!(outcome, PreviewOutcome::Displayed(expected_placement));
        assert_eq!(display.shown.len(), 1);
        assert_eq!(display.shown[0].0, expected_placement);
        assert_eq!(display.shown[0].1, PREVIEW_NOTIFICATION_TITLE);
        assert_eq!(display.shown[0].2, PREVIEW_NOTIFICATION_BODY);

        hide_overlay_preview(&mut display).unwrap();
        assert_eq!(display.hides, 1);

        // Missing controller returns Err without displaying.
        display.controllers = (None, Some(4));
        assert!(preview_overlay(&page, false, &mut display).is_err());
        assert_eq!(display.shown.len(), 1);

        // Invalid placement settings return Err.
        display.controllers = (Some(3), Some(4));
        page.values.overlay_x = 9.0;
        assert!(preview_overlay(&page, false, &mut display).is_err());
        page.values.overlay_x = 0.25;

        // Display backend failure propagates as Err.
        display.fail_show = Some("SetOverlayRaw failed".into());
        assert_eq!(
            preview_overlay(&page, false, &mut display).unwrap_err(),
            "SetOverlayRaw failed"
        );
        display.fail_hide = Some("HideOverlay failed".into());
        assert_eq!(
            hide_overlay_preview(&mut display).unwrap_err(),
            "HideOverlay failed"
        );
    }

    #[test]
    fn stage_s2_vr_page_exposes_all_twenty_vr_editable_schema_settings() {
        let schema_backed: Vec<_> = SettingId::ALL
            .into_iter()
            .filter_map(SettingId::schema_key)
            .collect();
        assert_eq!(
            schema_backed.len(),
            20,
            "Stage S2 requires all 20 VR-editable schema items on the VR settings page"
        );
        for key in schema::SettingKey::ALL {
            let expected_in_vr = matches!(schema::spec(key).vr, schema::VrAccess::Editable);
            assert_eq!(
                schema_backed.contains(&key),
                expected_in_vr,
                "VR exposure mismatch for {key:?}"
            );
        }
        let (title, summary, reason) = SettingsPage::pc_only_settings_notice();
        assert!(!title.is_empty());
        assert!(!summary.is_empty());
        assert!(!reason.is_empty());
    }

    #[test]
    fn stage_s2_new_vr_steppers_and_toggles_validate_against_core_schema() {
        let cases: [(SettingId, f64, f64, &str); 5] = [
            (
                SettingId::NotificationVolume,
                0.0,
                100.0,
                "NOTIFICATION_VOLUME",
            ),
            (SettingId::MaxTitleLength, 10.0, 200.0, "MAX_TITLE_LENGTH"),
            (
                SettingId::MaxContentLength,
                10.0,
                2000.0,
                "MAX_CONTENT_LENGTH",
            ),
            (
                SettingId::RecoveryDelaySecs,
                5.0,
                120.0,
                "XSOVERLAY_RECOVERY_DELAY_SECS",
            ),
            (
                SettingId::RecoveryMaxRestarts,
                1.0,
                10.0,
                "XSOVERLAY_RECOVERY_MAX_RESTARTS",
            ),
        ];

        for (item, min, max, key) in cases {
            let step = item.spec().step.unwrap();
            let base = default_page();

            let near_min = set_numeric_setting(&base, item, round_step(min + step))
                .unwrap()
                .page;
            let at_min = step_setting(&near_min, item, StepDirection::Decrease).unwrap();
            assert_eq!(at_min.page.value_of(item), SettingValue::Number(min));
            assert!(step_setting(&at_min.page, item, StepDirection::Decrease)
                .unwrap_err()
                .contains(key));

            let near_max = set_numeric_setting(&base, item, round_step(max - step))
                .unwrap()
                .page;
            let at_max = step_setting(&near_max, item, StepDirection::Increase).unwrap();
            assert_eq!(at_max.page.value_of(item), SettingValue::Number(max));
            assert!(step_setting(&at_max.page, item, StepDirection::Increase)
                .unwrap_err()
                .contains(key));
        }

        // NotificationSoundOnly requires sound configured + volume > 0%.
        let mut page = default_page();
        assert!(page.sound_only_disabled_reason().is_some());
        let err = activate_setting(&page, SettingId::NotificationSoundOnly).unwrap_err();
        assert_eq!(err, schema::SOUND_ONLY_CONDITION.validation_error());

        page.values.notification_sound_configured = true;
        assert!(page.sound_only_disabled_reason().is_some());
        assert_eq!(
            activate_setting(&page, SettingId::NotificationSoundOnly).unwrap_err(),
            schema::SOUND_ONLY_CONDITION.validation_error()
        );

        page = set_numeric_setting(&page, SettingId::NotificationVolume, 50.0)
            .unwrap()
            .page;
        assert_eq!(page.values.notification_volume, 0.5);
        assert!(page.sound_only_disabled_reason().is_none());

        let enabled = activate_setting(&page, SettingId::NotificationSoundOnly).unwrap();
        assert!(enabled.page.values.notification_sound_only);
        assert_eq!(
            enabled.command,
            Some(SettingsCommand::SaveSettings(SettingsPatch {
                notification_sound_only: Some(true),
                ..SettingsPatch::default()
            }))
        );

        // Lowering volume to 0% while sound_only is active is rejected by Core validation.
        assert_eq!(
            set_numeric_setting(&enabled.page, SettingId::NotificationVolume, 0.0).unwrap_err(),
            schema::SOUND_ONLY_CONDITION.validation_error()
        );

        // New toggles emit targeted patches.
        let toggled_steamvr = activate_setting(&page, SettingId::RecoveryOnlyWhileSteamVr).unwrap();
        assert!(
            !toggled_steamvr
                .page
                .values
                .xsoverlay_recovery_only_while_steamvr
        );
        assert_eq!(
            toggled_steamvr.command,
            Some(SettingsCommand::SaveSettings(SettingsPatch {
                xsoverlay_recovery_only_while_steamvr: Some(false),
                ..SettingsPatch::default()
            }))
        );

        let toggled_exit = activate_setting(&page, SettingId::AutoExitWithVr).unwrap();
        assert!(!toggled_exit.page.values.auto_exit_with_vr);
        assert_eq!(
            toggled_exit.command,
            Some(SettingsCommand::SaveSettings(SettingsPatch {
                auto_exit_with_vr: Some(false),
                ..SettingsPatch::default()
            }))
        );
    }

    #[test]
    fn stage_s2_tabs_switch_by_click_and_sync_with_scroll_focus() {
        let page = default_page();
        assert_eq!(page.active_tab(), SettingsTab::Notification);
        assert_eq!(page.active_tab_items().len(), 7);

        let regions = overlay_render::dashboard_hit_regions(&page);
        let overlay_tab = regions
            .iter()
            .find(|r| r.part == HitPart::SelectTab(SettingsTab::Overlay))
            .expect("overlay tab hit region");
        let center = [
            overlay_tab.rect.x + overlay_tab.rect.width * 0.5,
            overlay_tab.rect.y + overlay_tab.rect.height * 0.5,
        ];

        // Hovering a tab button does not switch tabs prematurely.
        let input = DashboardInput::default();
        let moved = apply_dashboard_event(
            &input,
            &page,
            &regions,
            DashboardEvent::Move {
                position: center,
                cursor: 0,
            },
        );
        assert_eq!(moved.page.active_tab(), SettingsTab::Notification);

        // Clicking a tab button switches active_tab and focuses its first item.
        let down = apply_dashboard_event(
            &moved.input,
            &moved.page,
            &regions,
            DashboardEvent::Down {
                position: center,
                button: PRIMARY_MOUSE_BUTTON,
                cursor: 0,
            },
        );
        let up = apply_dashboard_event(
            &down.input,
            &down.page,
            &regions,
            DashboardEvent::Up {
                position: center,
                button: PRIMARY_MOUSE_BUTTON,
                cursor: 0,
            },
        );
        assert_eq!(up.page.active_tab(), SettingsTab::Overlay);
        assert_eq!(up.page.focused(), SettingId::OverlayMode);
        assert_eq!(up.command, None);

        // Scrolling past the end of Tab 1 automatically enters Tab 2.
        let last_notification = focus_item(&page, SettingId::ResetDefaults).unwrap();
        let next = move_focus(&last_notification, FocusDirection::Next);
        assert_eq!(next.focused(), SettingId::OverlayMode);
        assert_eq!(next.active_tab(), SettingsTab::Overlay);
    }

    #[test]
    fn vr_tabs_and_item_order_match_schema_groups() {
        let page = default_page();
        assert_eq!(
            SettingsTab::ALL.map(SettingsTab::label),
            ["通知", "オーバーレイ", "動作設定"]
        );
        assert_eq!(page.tab_items(SettingsTab::Notification).len(), 7);
        assert_eq!(page.tab_items(SettingsTab::Overlay).len(), 11);
        assert_eq!(page.tab_items(SettingsTab::Behavior).len(), 7);

        for tab in SettingsTab::ALL {
            let expected_keys: Vec<schema::SettingKey> = tab
                .groups()
                .iter()
                .flat_map(|g| g.keys().iter().copied())
                .filter(|k| matches!(schema::spec(*k).vr, schema::VrAccess::Editable))
                .collect();
            let actual_keys: Vec<schema::SettingKey> = page
                .tab_items(tab)
                .into_iter()
                .filter_map(SettingId::schema_key)
                .collect();
            assert_eq!(
                actual_keys, expected_keys,
                "VR tab {tab:?} schema key order diverged from SettingGroup"
            );
        }
    }
}

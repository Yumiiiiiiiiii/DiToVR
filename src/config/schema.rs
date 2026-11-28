//! Single source of truth for all user-editable DiToVR settings.
//!
//! Core validation, the SteamVR Dashboard settings page, the desktop UI, and runtime live-apply
//! checks all read labels, descriptions, defaults, ranges, steps, units, choices, enable
//! conditions, apply semantics, and VR availability from here so every surface stays in lockstep.

use super::{Config, OverlayAnchor, OverlayMode, ThemePreference};
use crate::discord::receive::ReceiveMode;
use std::ops::RangeInclusive;

/// Stable identifier for every user-editable setting covered by the unified schema (30 items).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingKey {
    // Overlay mode & placement (10)
    OverlayMode,
    OverlayAnchor,
    OverlayX,
    OverlayY,
    OverlayZ,
    OverlayDistanceM,
    OverlayWidthM,
    OverlayScale,
    OverlayRotationDeg,
    OverlayOpacity,
    // Notification delivery & display (5 VR-editable)
    NotificationSoundOnly,
    NotificationVolume,
    NotificationTimeout,
    MaxTitleLength,
    MaxContentLength,
    // XSOverlay recovery & SteamVR exit (5 VR-editable)
    XsOverlayRecovery,
    XsOverlayRecoveryOnlyWhileSteamVr,
    XsOverlayRecoveryDelaySecs,
    XsOverlayRecoveryMaxRestarts,
    AutoExitWithVr,
    // Desktop-only settings (10)
    ClientId,
    ClientSecret,
    RedirectUri,
    BotToken,
    BotGuildId,
    BotUserId,
    WhitelistChannelIds,
    NotificationSound,
    ReceiveMode,
    Theme,
}

/// Logical setting group shared by the Desktop UI and SteamVR Dashboard settings page.
///
/// Both surfaces read group names, descriptions, and item ordering from here so tabs and sections
/// stay consistent across PC and VR.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingGroup {
    /// 「通知」: 通知の届け方・受信する通知・通知の表示時間
    Notification,
    /// 「音・表示」: 音源・音量・タイトル上限・本文上限
    SoundAndDisplay,
    /// 「配置と方式」: 通知の表示方式・固定方式・位置・サイズ・透明度
    Overlay,
    /// 「自動復旧・起動」: XSOverlay 自動復旧・VR 連動終了
    RecoveryAndStartup,
    /// 「接続」: Discord 連携と通知の許可リスト（PC 専用）
    Connection,
}

const GROUP_NOTIFICATION_KEYS: [SettingKey; 3] = [
    SettingKey::NotificationSoundOnly,
    SettingKey::ReceiveMode,
    SettingKey::NotificationTimeout,
];

const GROUP_SOUND_AND_DISPLAY_KEYS: [SettingKey; 4] = [
    SettingKey::NotificationSound,
    SettingKey::NotificationVolume,
    SettingKey::MaxTitleLength,
    SettingKey::MaxContentLength,
];

const GROUP_OVERLAY_KEYS: [SettingKey; 10] = [
    SettingKey::OverlayMode,
    SettingKey::OverlayAnchor,
    SettingKey::OverlayX,
    SettingKey::OverlayY,
    SettingKey::OverlayZ,
    SettingKey::OverlayDistanceM,
    SettingKey::OverlayWidthM,
    SettingKey::OverlayScale,
    SettingKey::OverlayRotationDeg,
    SettingKey::OverlayOpacity,
];

const GROUP_RECOVERY_AND_STARTUP_KEYS: [SettingKey; 5] = [
    SettingKey::XsOverlayRecovery,
    SettingKey::XsOverlayRecoveryOnlyWhileSteamVr,
    SettingKey::XsOverlayRecoveryDelaySecs,
    SettingKey::XsOverlayRecoveryMaxRestarts,
    SettingKey::AutoExitWithVr,
];

const GROUP_CONNECTION_KEYS: [SettingKey; 7] = [
    SettingKey::ClientId,
    SettingKey::ClientSecret,
    SettingKey::RedirectUri,
    SettingKey::BotToken,
    SettingKey::BotGuildId,
    SettingKey::BotUserId,
    SettingKey::WhitelistChannelIds,
];

impl SettingGroup {
    /// Ordered list of all 5 setting groups aligned with Desktop and VR navigation order.
    pub const ALL: [Self; 5] = [
        Self::Notification,
        Self::SoundAndDisplay,
        Self::Overlay,
        Self::RecoveryAndStartup,
        Self::Connection,
    ];

    /// User-visible group heading shared between Desktop and VR.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Notification => "通知",
            Self::SoundAndDisplay => "音・表示",
            Self::Overlay => "配置と方式",
            Self::RecoveryAndStartup => "自動復旧・起動",
            Self::Connection => "接続",
        }
    }

    /// Short description shown beneath the group heading.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Notification => "通知の届け方・受信対象・表示時間を設定します。",
            Self::SoundAndDisplay => "通知音・音量・タイトルや本文の文字数上限を設定します。",
            Self::Overlay => "通知を表示するオーバーレイ方式と位置・サイズ・見た目を調整します。",
            Self::RecoveryAndStartup => "XSOverlay の自動復旧と SteamVR 終了時の連動を設定します。",
            Self::Connection => "Discord 連携と通知の許可リストを設定します（PC 専用）。",
        }
    }

    /// Canonical ordered list of schema keys belonging to this group.
    pub const fn keys(self) -> &'static [SettingKey] {
        match self {
            Self::Notification => &GROUP_NOTIFICATION_KEYS,
            Self::SoundAndDisplay => &GROUP_SOUND_AND_DISPLAY_KEYS,
            Self::Overlay => &GROUP_OVERLAY_KEYS,
            Self::RecoveryAndStartup => &GROUP_RECOVERY_AND_STARTUP_KEYS,
            Self::Connection => &GROUP_CONNECTION_KEYS,
        }
    }
}

/// How saving a change to this setting takes effect in the runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyKind {
    /// Applied immediately without restarting receivers or recreating overlays.
    Live,
    /// Requires restarting notification receivers to pick up the new value.
    RestartReceivers,
    /// Switches the active notification overlay route while keeping the OpenVR host alive.
    RebuildOverlay,
}

/// Whether this setting can be edited on the SteamVR Dashboard settings page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VrAccess {
    Editable,
    DesktopOnly(&'static str),
}

/// Conditional requirement that must hold before a setting can be enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableCondition {
    /// Requires a configured notification sound and volume > 0%.
    RequireAudibleSound {
        validation_error: &'static str,
        disabled_reason: &'static str,
    },
}

impl EnableCondition {
    /// Validate enabling `notification_sound_only` against sound presence and volume (`0.0..=1.0`).
    pub const fn check_audible(
        &self,
        sound_configured: bool,
        volume: f64,
    ) -> Result<(), &'static str> {
        match *self {
            Self::RequireAudibleSound {
                validation_error, ..
            } => {
                if sound_configured && volume > 0.0 {
                    Ok(())
                } else {
                    Err(validation_error)
                }
            }
        }
    }

    pub const fn disabled_reason(&self) -> &'static str {
        match *self {
            Self::RequireAudibleSound {
                disabled_reason, ..
            } => disabled_reason,
        }
    }

    pub const fn validation_error(&self) -> &'static str {
        match *self {
            Self::RequireAudibleSound {
                validation_error, ..
            } => validation_error,
        }
    }
}

/// Typed value carried by a [`ChoiceOption`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChoiceValue {
    Bool(bool),
    OverlayMode(OverlayMode),
    OverlayAnchor(OverlayAnchor),
    ReceiveMode(ReceiveMode),
    Theme(ThemePreference),
}

/// Single option in a [`ValueKind::Choice`] setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChoiceOption {
    pub value: ChoiceValue,
    pub label: &'static str,
    pub description: &'static str,
}

/// Numeric constraints and formatting metadata for a [`ValueKind::Number`] setting.
///
/// `min`, `max`, and `step` are expressed in UI display units (e.g. `0..=100` `%` for volume).
/// Dividing by `config_divisor` (`1.0` for most fields, `100.0` for `NotificationVolume`) maps
/// to the stored [`Config`] representation (`0.0..=1.0`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NumberSpec {
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub unit: &'static str,
    pub decimals: usize,
    pub signed: bool,
    pub config_divisor: f64,
    pub validation_error: &'static str,
}

impl NumberSpec {
    pub const fn range(&self) -> RangeInclusive<f64> {
        self.min..=self.max
    }

    pub fn config_min(&self) -> f64 {
        self.min / self.config_divisor
    }

    pub fn config_max(&self) -> f64 {
        self.max / self.config_divisor
    }

    pub fn config_step(&self) -> f64 {
        self.step / self.config_divisor
    }

    /// Check whether a UI-unit value lies within `[min, max]`.
    pub fn contains(&self, value: f64) -> bool {
        value.is_finite() && self.range().contains(&value)
    }

    /// Check whether a `Config`-unit value lies within `[config_min, config_max]`.
    pub fn contains_config(&self, value: f64) -> bool {
        value.is_finite() && (self.config_min()..=self.config_max()).contains(&value)
    }

    /// Validate a value in `Config` units (same as UI units when `config_divisor == 1.0`).
    pub fn validate(&self, value: f64) -> Result<(), &'static str> {
        if self.contains_config(value) {
            Ok(())
        } else {
            Err(self.validation_error)
        }
    }

    /// Validate an integer `Config` value against `[min, max]`.
    pub fn validate_usize(&self, value: usize) -> Result<(), &'static str> {
        let min = self.min as usize;
        let max = self.max as usize;
        if (min..=max).contains(&value) {
            Ok(())
        } else {
            Err(self.validation_error)
        }
    }

    /// Validate a `u32` `Config` value against `[min, max]`.
    pub fn validate_u32(&self, value: u32) -> Result<(), &'static str> {
        let min = self.min as u32;
        let max = self.max as u32;
        if (min..=max).contains(&value) {
            Ok(())
        } else {
            Err(self.validation_error)
        }
    }

    /// Round floating-point step arithmetic noise (e.g. `0.1 + 0.2`) and normalize `-0.0`.
    pub fn round_step(value: f64) -> f64 {
        let rounded = (value * 1_000_000.0).round() / 1_000_000.0;
        if rounded == 0.0 {
            0.0
        } else {
            rounded
        }
    }

    /// Step `current` (in UI units) by `delta_steps * self.step`, clamping to `[self.min, self.max]`.
    pub fn step_clamped(&self, current: f64, delta_steps: i32) -> f64 {
        let next = current + self.step * f64::from(delta_steps);
        Self::round_step(next.clamp(self.min, self.max))
    }

    /// Step `current` (in `Config` units) by `delta_steps * self.config_step()`, clamping to
    /// `[self.config_min(), self.config_max()]`.
    pub fn step_clamped_config(&self, current: f64, delta_steps: i32) -> f64 {
        let next = current + self.config_step() * f64::from(delta_steps);
        Self::round_step(next.clamp(self.config_min(), self.config_max()))
    }

    /// Format a numeric value for text input fields without losing existing custom precision.
    pub fn format_input(&self, value: f64) -> String {
        let value = if value == 0.0 { 0.0 } else { value };
        let scale = 10_f64.powi(self.decimals as i32);
        let rounded = (value * scale).round() / scale;
        if (rounded - value).abs() <= 1e-9 {
            format!("{:.*}", self.decimals, rounded)
        } else {
            value.to_string()
        }
    }

    /// Format the allowed range (e.g. `-2.0〜2.0 m`, `1〜30秒`, `0〜100%`) for UI guidance.
    pub fn format_range(&self) -> String {
        let min = Self::trim_range_bound(self.min, self.decimals);
        let max = Self::trim_range_bound(self.max, self.decimals);
        if self.unit.is_empty() {
            format!("{min}〜{max}")
        } else if matches!(self.unit, "秒" | "°" | "x" | "%" | "文字" | "回") {
            format!("{min}〜{max}{}", self.unit)
        } else {
            format!("{min}〜{max} {}", self.unit)
        }
    }

    fn trim_range_bound(value: f64, decimals: usize) -> String {
        if decimals == 0 {
            format!("{value:.0}")
        } else {
            let s = format!("{:.*}", decimals, value);
            let trimmed = s.trim_end_matches('0');
            if trimmed.ends_with('.') {
                format!("{trimmed}0")
            } else {
                trimmed.to_owned()
            }
        }
    }
}

/// Value domain and UI control hint for a setting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ValueKind {
    Bool,
    Choice(&'static [ChoiceOption]),
    Number(NumberSpec),
    Text,
    Secret,
    StringList,
    FileOrPreset,
}

/// Typed default value for a setting (in `Config` representation).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DefaultValue {
    Bool(bool),
    OverlayMode(OverlayMode),
    OverlayAnchor(OverlayAnchor),
    ReceiveMode(ReceiveMode),
    Theme(ThemePreference),
    Number(f64),
    Text(&'static str),
    EmptyList,
}

/// Complete static specification of one setting item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingSpec {
    pub key: SettingKey,
    pub id: &'static str,
    pub json_key: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub group: Option<SettingGroup>,
    pub group_order: u8,
    pub kind: ValueKind,
    pub default: DefaultValue,
    pub enable_condition: Option<EnableCondition>,
    pub apply: ApplyKind,
    pub vr: VrAccess,
}

impl SettingSpec {
    pub const fn number(&self) -> Option<NumberSpec> {
        match self.kind {
            ValueKind::Number(spec) => Some(spec),
            _ => None,
        }
    }

    pub const fn choices(&self) -> Option<&'static [ChoiceOption]> {
        match self.kind {
            ValueKind::Choice(options) => Some(options),
            _ => None,
        }
    }

    pub const fn default_f64(&self) -> Option<f64> {
        match self.default {
            DefaultValue::Number(value) => Some(value),
            _ => None,
        }
    }

    pub const fn default_bool(&self) -> Option<bool> {
        match self.default {
            DefaultValue::Bool(value) => Some(value),
            _ => None,
        }
    }

    pub const fn default_text(&self) -> Option<&'static str> {
        match self.default {
            DefaultValue::Text(value) => Some(value),
            _ => None,
        }
    }
}

/// Concise notice shown on the VR Dashboard settings page explaining PC-only settings.
pub const VR_DESKTOP_ONLY_TITLE: &str = "PC 側の設定";
pub const VR_DESKTOP_ONLY_SUMMARY: &str =
    "Discord 連携・通知音のファイル・受信する通知・画面の外観は、PC の DiToVR の設定で変更します。";
pub const VR_DESKTOP_ONLY_REASON: &str =
    "理由: テキスト入力・秘密情報・ファイル選択・デスクトップ画面専用のため";

pub const OVERLAY_MODE_OPTIONS: [ChoiceOption; 4] = [
    ChoiceOption {
        value: ChoiceValue::OverlayMode(OverlayMode::Xsoverlay),
        label: "XSOverlay（既定）",
        description: "XSOverlay に通知を表示します。",
    },
    ChoiceOption {
        value: ChoiceValue::OverlayMode(OverlayMode::Auto),
        label: "自動",
        description: "SteamVR 独自を優先し、使えなければ XSOverlay を使います。",
    },
    ChoiceOption {
        value: ChoiceValue::OverlayMode(OverlayMode::Native),
        label: "SteamVR 独自オーバーレイ",
        description: "SteamVR 独自のオーバーレイに通知を表示します。",
    },
    ChoiceOption {
        value: ChoiceValue::OverlayMode(OverlayMode::Disabled),
        label: "無効",
        description: "通知オーバーレイを表示しません。",
    },
];

pub const OVERLAY_ANCHOR_OPTIONS: [ChoiceOption; 4] = [
    ChoiceOption {
        value: ChoiceValue::OverlayAnchor(OverlayAnchor::Hmd),
        label: "HMD",
        description: "ヘッドセットの動きに合わせて表示します。",
    },
    ChoiceOption {
        value: ChoiceValue::OverlayAnchor(OverlayAnchor::Left),
        label: "左手",
        description: "左コントローラーを基準に表示します。",
    },
    ChoiceOption {
        value: ChoiceValue::OverlayAnchor(OverlayAnchor::Right),
        label: "右手",
        description: "右コントローラーを基準に表示します。",
    },
    ChoiceOption {
        value: ChoiceValue::OverlayAnchor(OverlayAnchor::World),
        label: "空間固定",
        description: "VR 空間内の固定位置に表示します。",
    },
];

pub const NOTIFICATION_SOUND_ONLY_OPTIONS: [ChoiceOption; 2] = [
    ChoiceOption {
        value: ChoiceValue::Bool(false),
        label: "表示＋通知音",
        description: "VR 内の通知表示と通知音の両方を使います。",
    },
    ChoiceOption {
        value: ChoiceValue::Bool(true),
        label: "通知音のみ",
        description: "通知を表示せず、通知音だけを鳴らします。",
    },
];

pub const RECEIVE_MODE_OPTIONS: [ChoiceOption; 3] = [
    ChoiceOption {
        value: ChoiceValue::ReceiveMode(ReceiveMode::Normal),
        label: "すべての通知",
        description: "受信したすべての通知を転送します。",
    },
    ChoiceOption {
        value: ChoiceValue::ReceiveMode(ReceiveMode::Whitelist),
        label: "許可リストのみ",
        description: "許可リストに登録したチャンネルだけ転送します。",
    },
    ChoiceOption {
        value: ChoiceValue::ReceiveMode(ReceiveMode::Auto),
        label: "Discordの状態で自動判別",
        description: "取り込み中などは許可リストのみへ自動で切り替えます。",
    },
];

pub const THEME_OPTIONS: [ChoiceOption; 3] = [
    ChoiceOption {
        value: ChoiceValue::Theme(ThemePreference::System),
        label: "システムに合わせる",
        description: "Windows のテーマに合わせて切り替えます。",
    },
    ChoiceOption {
        value: ChoiceValue::Theme(ThemePreference::Light),
        label: "ライト",
        description: "明るい配色で表示します。",
    },
    ChoiceOption {
        value: ChoiceValue::Theme(ThemePreference::Dark),
        label: "ダーク",
        description: "暗い配色で表示します。",
    },
];

pub const SOUND_ONLY_CONDITION: EnableCondition = EnableCondition::RequireAudibleSound {
    validation_error:
        "NOTIFICATION_SOUND_ONLY 通知音のみを使うには、通知音を選び音量を1%以上にしてください。",
    disabled_reason: "通知音を選び、音量を 1% 以上にすると有効にできます。",
};

const OVERLAY_MODE_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::OverlayMode,
    id: "overlay_mode",
    json_key: "OVERLAY_MODE",
    label: "通知の表示方式",
    description: "VR 内で通知を表示するオーバーレイ方式を選びます。",
    group: Some(SettingGroup::Overlay),
    group_order: 0,
    kind: ValueKind::Choice(&OVERLAY_MODE_OPTIONS),
    default: DefaultValue::OverlayMode(OverlayMode::Xsoverlay),
    enable_condition: None,
    apply: ApplyKind::RebuildOverlay,
    vr: VrAccess::Editable,
};

const OVERLAY_ANCHOR_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::OverlayAnchor,
    id: "overlay_anchor",
    json_key: "OVERLAY_ANCHOR",
    label: "固定方式",
    description: "独自オーバーレイを基準にする座標系を選びます。",
    group: Some(SettingGroup::Overlay),
    group_order: 1,
    kind: ValueKind::Choice(&OVERLAY_ANCHOR_OPTIONS),
    default: DefaultValue::OverlayAnchor(OverlayAnchor::Hmd),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const OVERLAY_X_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::OverlayX,
    id: "overlay_x",
    json_key: "OVERLAY_X",
    label: "位置 X",
    description: "独自オーバーレイの左右位置（m）を調整します。",
    group: Some(SettingGroup::Overlay),
    group_order: 2,
    kind: ValueKind::Number(NumberSpec {
        min: -2.0,
        max: 2.0,
        step: 0.05,
        unit: "m",
        decimals: 2,
        signed: true,
        config_divisor: 1.0,
        validation_error: "OVERLAY_X は -2.0 ～ 2.0 m にしてください。",
    }),
    default: DefaultValue::Number(0.0),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const OVERLAY_Y_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::OverlayY,
    id: "overlay_y",
    json_key: "OVERLAY_Y",
    label: "位置 Y",
    description: "独自オーバーレイの上下位置（m）を調整します。",
    group: Some(SettingGroup::Overlay),
    group_order: 3,
    kind: ValueKind::Number(NumberSpec {
        min: -2.0,
        max: 2.0,
        step: 0.05,
        unit: "m",
        decimals: 2,
        signed: true,
        config_divisor: 1.0,
        validation_error: "OVERLAY_Y は -2.0 ～ 2.0 m にしてください。",
    }),
    default: DefaultValue::Number(0.0),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const OVERLAY_Z_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::OverlayZ,
    id: "overlay_z",
    json_key: "OVERLAY_Z",
    label: "位置 Z",
    description: "独自オーバーレイの前後オフセット（m）を調整します。",
    group: Some(SettingGroup::Overlay),
    group_order: 4,
    kind: ValueKind::Number(NumberSpec {
        min: -2.0,
        max: 2.0,
        step: 0.05,
        unit: "m",
        decimals: 2,
        signed: true,
        config_divisor: 1.0,
        validation_error: "OVERLAY_Z は -2.0 ～ 2.0 m にしてください。",
    }),
    default: DefaultValue::Number(0.0),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const OVERLAY_DISTANCE_M_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::OverlayDistanceM,
    id: "overlay_distance_m",
    json_key: "OVERLAY_DISTANCE_M",
    label: "距離",
    description: "基準位置から独自オーバーレイまでの距離（m）を調整します。",
    group: Some(SettingGroup::Overlay),
    group_order: 5,
    kind: ValueKind::Number(NumberSpec {
        min: 0.5,
        max: 3.0,
        step: 0.05,
        unit: "m",
        decimals: 2,
        signed: false,
        config_divisor: 1.0,
        validation_error: "OVERLAY_DISTANCE_M は 0.5 ～ 3.0 m にしてください。",
    }),
    default: DefaultValue::Number(1.0),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const OVERLAY_WIDTH_M_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::OverlayWidthM,
    id: "overlay_width_m",
    json_key: "OVERLAY_WIDTH_M",
    label: "幅",
    description: "独自オーバーレイの横幅（m）を調整します。",
    group: Some(SettingGroup::Overlay),
    group_order: 6,
    kind: ValueKind::Number(NumberSpec {
        min: 0.1,
        max: 1.0,
        step: 0.05,
        unit: "m",
        decimals: 2,
        signed: false,
        config_divisor: 1.0,
        validation_error: "OVERLAY_WIDTH_M は 0.1 ～ 1.0 m にしてください。",
    }),
    default: DefaultValue::Number(0.6),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const OVERLAY_SCALE_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::OverlayScale,
    id: "overlay_scale",
    json_key: "OVERLAY_SCALE",
    label: "拡大率",
    description: "独自オーバーレイの表示倍率を調整します。",
    group: Some(SettingGroup::Overlay),
    group_order: 7,
    kind: ValueKind::Number(NumberSpec {
        min: 0.5,
        max: 2.0,
        step: 0.1,
        unit: "x",
        decimals: 1,
        signed: false,
        config_divisor: 1.0,
        validation_error: "OVERLAY_SCALE は 0.5 ～ 2.0 にしてください。",
    }),
    default: DefaultValue::Number(1.0),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const OVERLAY_ROTATION_DEG_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::OverlayRotationDeg,
    id: "overlay_rotation_deg",
    json_key: "OVERLAY_ROTATION_DEG",
    label: "回転",
    description: "独自オーバーレイの水平方向の向き（°）を調整します。",
    group: Some(SettingGroup::Overlay),
    group_order: 8,
    kind: ValueKind::Number(NumberSpec {
        min: -180.0,
        max: 180.0,
        step: 5.0,
        unit: "°",
        decimals: 0,
        signed: false,
        config_divisor: 1.0,
        validation_error: "OVERLAY_ROTATION_DEG は -180 ～ 180 度にしてください。",
    }),
    default: DefaultValue::Number(0.0),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const OVERLAY_OPACITY_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::OverlayOpacity,
    id: "overlay_opacity",
    json_key: "OVERLAY_OPACITY",
    label: "透明度",
    description: "独自オーバーレイの不透明度（0.1〜1.0）を調整します。",
    group: Some(SettingGroup::Overlay),
    group_order: 9,
    kind: ValueKind::Number(NumberSpec {
        min: 0.1,
        max: 1.0,
        step: 0.05,
        unit: "",
        decimals: 2,
        signed: false,
        config_divisor: 1.0,
        validation_error: "OVERLAY_OPACITY は 0.1 ～ 1.0 にしてください。",
    }),
    default: DefaultValue::Number(1.0),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const NOTIFICATION_SOUND_ONLY_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::NotificationSoundOnly,
    id: "notification_sound_only",
    json_key: "NOTIFICATION_SOUND_ONLY",
    label: "通知の届け方",
    description: "表示と通知音、または通知音のみを選びます。",
    group: Some(SettingGroup::Notification),
    group_order: 0,
    kind: ValueKind::Choice(&NOTIFICATION_SOUND_ONLY_OPTIONS),
    default: DefaultValue::Bool(false),
    enable_condition: Some(SOUND_ONLY_CONDITION),
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::Editable,
};

const NOTIFICATION_VOLUME_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::NotificationVolume,
    id: "notification_volume",
    json_key: "NOTIFICATION_VOLUME",
    label: "通知音の音量",
    description: "通知音を再生する音量（0〜100%）を調整します。",
    group: Some(SettingGroup::SoundAndDisplay),
    group_order: 1,
    kind: ValueKind::Number(NumberSpec {
        min: 0.0,
        max: 100.0,
        step: 5.0,
        unit: "%",
        decimals: 0,
        signed: false,
        config_divisor: 100.0,
        validation_error: "NOTIFICATION_VOLUME は 0.0 ～ 1.0 にしてください。",
    }),
    default: DefaultValue::Number(0.0),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::Editable,
};

const NOTIFICATION_TIMEOUT_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::NotificationTimeout,
    id: "notification_timeout",
    json_key: "NOTIFICATION_TIMEOUT",
    label: "通知の表示時間",
    description: "通知を表示し続ける時間（秒）を設定します。",
    group: Some(SettingGroup::Notification),
    group_order: 2,
    kind: ValueKind::Number(NumberSpec {
        min: 1.0,
        max: 30.0,
        step: 1.0,
        unit: "秒",
        decimals: 0,
        signed: false,
        config_divisor: 1.0,
        validation_error: "NOTIFICATION_TIMEOUT は 1.0 ～ 30.0 秒にしてください。",
    }),
    default: DefaultValue::Number(5.0),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const MAX_TITLE_LENGTH_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::MaxTitleLength,
    id: "max_title_length",
    json_key: "MAX_TITLE_LENGTH",
    label: "タイトル上限",
    description: "通知タイトルの最大文字数（10〜200文字）を設定します。",
    group: Some(SettingGroup::SoundAndDisplay),
    group_order: 2,
    kind: ValueKind::Number(NumberSpec {
        min: 10.0,
        max: 200.0,
        step: 5.0,
        unit: "文字",
        decimals: 0,
        signed: false,
        config_divisor: 1.0,
        validation_error: "MAX_TITLE_LENGTH は 10 ～ 200 にしてください。",
    }),
    default: DefaultValue::Number(35.0),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::Editable,
};

const MAX_CONTENT_LENGTH_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::MaxContentLength,
    id: "max_content_length",
    json_key: "MAX_CONTENT_LENGTH",
    label: "本文上限",
    description: "通知本文の最大文字数（10〜2000文字）を設定します。",
    group: Some(SettingGroup::SoundAndDisplay),
    group_order: 3,
    kind: ValueKind::Number(NumberSpec {
        min: 10.0,
        max: 2000.0,
        step: 10.0,
        unit: "文字",
        decimals: 0,
        signed: false,
        config_divisor: 1.0,
        validation_error: "MAX_CONTENT_LENGTH は 10 ～ 2000 にしてください。",
    }),
    default: DefaultValue::Number(70.0),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::Editable,
};

const XSOVERLAY_RECOVERY_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::XsOverlayRecovery,
    id: "xsoverlay_recovery",
    json_key: "XSOVERLAY_RECOVERY",
    label: "XSOverlay 自動復旧",
    description: "XSOverlay が停止したときに自動で再起動します。",
    group: Some(SettingGroup::RecoveryAndStartup),
    group_order: 0,
    kind: ValueKind::Bool,
    default: DefaultValue::Bool(false),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const XSOVERLAY_RECOVERY_ONLY_WHILE_STEAMVR_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::XsOverlayRecoveryOnlyWhileSteamVr,
    id: "xsoverlay_recovery_only_while_steamvr",
    json_key: "XSOVERLAY_RECOVERY_ONLY_WHILE_STEAMVR",
    label: "SteamVR 起動中のみ監視",
    description: "SteamVR が起動している間だけ XSOverlay の自動復旧を行います。",
    group: Some(SettingGroup::RecoveryAndStartup),
    group_order: 1,
    kind: ValueKind::Bool,
    default: DefaultValue::Bool(true),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const XSOVERLAY_RECOVERY_DELAY_SECS_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::XsOverlayRecoveryDelaySecs,
    id: "xsoverlay_recovery_delay_secs",
    json_key: "XSOVERLAY_RECOVERY_DELAY_SECS",
    label: "再起動待機時間",
    description: "XSOverlay の終了検知から再起動までの待機時間（5〜120秒）を設定します。",
    group: Some(SettingGroup::RecoveryAndStartup),
    group_order: 2,
    kind: ValueKind::Number(NumberSpec {
        min: 5.0,
        max: 120.0,
        step: 5.0,
        unit: "秒",
        decimals: 0,
        signed: false,
        config_divisor: 1.0,
        validation_error: "XSOVERLAY_RECOVERY_DELAY_SECS は 5 ～ 120 秒にしてください。",
    }),
    default: DefaultValue::Number(10.0),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const XSOVERLAY_RECOVERY_MAX_RESTARTS_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::XsOverlayRecoveryMaxRestarts,
    id: "xsoverlay_recovery_max_restarts",
    json_key: "XSOVERLAY_RECOVERY_MAX_RESTARTS",
    label: "最大再起動回数",
    description: "連続して自動で再起動を試みる上限回数（1〜10回）を設定します。",
    group: Some(SettingGroup::RecoveryAndStartup),
    group_order: 3,
    kind: ValueKind::Number(NumberSpec {
        min: 1.0,
        max: 10.0,
        step: 1.0,
        unit: "回",
        decimals: 0,
        signed: false,
        config_divisor: 1.0,
        validation_error: "XSOVERLAY_RECOVERY_MAX_RESTARTS は 1 ～ 10 にしてください。",
    }),
    default: DefaultValue::Number(3.0),
    enable_condition: None,
    apply: ApplyKind::Live,
    vr: VrAccess::Editable,
};

const AUTO_EXIT_WITH_VR_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::AutoExitWithVr,
    id: "auto_exit_with_vr",
    json_key: "AUTO_EXIT_WITH_VR",
    label: "SteamVR 終了時に自動終了",
    description: "SteamVR の終了に合わせて DiToVR も自動で終了します。",
    group: Some(SettingGroup::RecoveryAndStartup),
    group_order: 4,
    kind: ValueKind::Bool,
    default: DefaultValue::Bool(true),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::Editable,
};

const CLIENT_ID_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::ClientId,
    id: "client_id",
    json_key: "CLIENT_ID",
    label: "OAuth2 / Client ID",
    description: "Discord Developer Portal の Application ID（数字）を入力します。",
    group: Some(SettingGroup::Connection),
    group_order: 0,
    kind: ValueKind::Text,
    default: DefaultValue::Text("YOUR_CLIENT_ID_HERE"),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::DesktopOnly(
        "Discord 連携のテキスト入力のため、PC の DiToVR の設定で変更します。",
    ),
};

const CLIENT_SECRET_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::ClientSecret,
    id: "client_secret",
    json_key: "CLIENT_SECRET",
    label: "Client Secret",
    description: "Discord OAuth2 の Client Secret を入力します（空欄なら現在の値を保持）。",
    group: Some(SettingGroup::Connection),
    group_order: 1,
    kind: ValueKind::Secret,
    default: DefaultValue::Text("YOUR_CLIENT_SECRET_HERE"),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::DesktopOnly("秘密情報の入力のため、PC の DiToVR の設定で変更します。"),
};

const REDIRECT_URI_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::RedirectUri,
    id: "redirect_uri",
    json_key: "REDIRECT_URI",
    label: "Redirect URI",
    description: "Discord OAuth2 のリダイレクト先 URL（http/https）を設定します。",
    group: Some(SettingGroup::Connection),
    group_order: 2,
    kind: ValueKind::Text,
    default: DefaultValue::Text("http://localhost/"),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::DesktopOnly("URL のテキスト入力のため、PC の DiToVR の設定で変更します。"),
};

const BOT_TOKEN_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::BotToken,
    id: "bot_token",
    json_key: "BOT_TOKEN",
    label: "Bot Token",
    description: "状態判別用 Bot のトークンを入力します（空欄なら現在の値を保持）。",
    group: Some(SettingGroup::Connection),
    group_order: 3,
    kind: ValueKind::Secret,
    default: DefaultValue::Text(""),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::DesktopOnly("秘密情報の入力のため、PC の DiToVR の設定で変更します。"),
};

const BOT_GUILD_ID_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::BotGuildId,
    id: "bot_guild_id",
    json_key: "BOT_GUILD_ID",
    label: "サーバーID",
    description: "Bot と自分が参加しているサーバーの ID（数字）を入力します。",
    group: Some(SettingGroup::Connection),
    group_order: 4,
    kind: ValueKind::Text,
    default: DefaultValue::Text(""),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::DesktopOnly("ID のテキスト入力のため、PC の DiToVR の設定で変更します。"),
};

const BOT_USER_ID_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::BotUserId,
    id: "bot_user_id",
    json_key: "BOT_USER_ID",
    label: "自分のユーザーID",
    description: "取り込み中状態を判別する自分の Discord ユーザー ID（数字）を入力します。",
    group: Some(SettingGroup::Connection),
    group_order: 5,
    kind: ValueKind::Text,
    default: DefaultValue::Text(""),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::DesktopOnly("ID のテキスト入力のため、PC の DiToVR の設定で変更します。"),
};

const WHITELIST_CHANNEL_IDS_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::WhitelistChannelIds,
    id: "whitelist_channel_ids",
    json_key: "WHITELIST_CHANNEL_IDS",
    label: "許可リスト",
    description: "通知を許可するチャンネル ID またはメッセージリンクを最大 32 件まで登録します。",
    group: Some(SettingGroup::Connection),
    group_order: 6,
    kind: ValueKind::StringList,
    default: DefaultValue::EmptyList,
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::DesktopOnly(
        "チャンネル ID・リンクの複数入力のため、PC の DiToVR の設定で変更します。",
    ),
};

const NOTIFICATION_SOUND_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::NotificationSound,
    id: "notification_sound",
    json_key: "NOTIFICATION_SOUND",
    label: "音源",
    description: "通知時に再生する音源（オフ／標準の通知音／音声ファイル）を選びます。",
    group: Some(SettingGroup::SoundAndDisplay),
    group_order: 0,
    kind: ValueKind::FileOrPreset,
    default: DefaultValue::Text(""),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::DesktopOnly("音声ファイルの選択が必要なため、PC の DiToVR の設定で変更します。"),
};

const RECEIVE_MODE_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::ReceiveMode,
    id: "receive_mode",
    json_key: "RECEIVE_MODE",
    label: "受信する通知",
    description: "すべて・許可リストのみ・自動判別から選びます。",
    group: Some(SettingGroup::Notification),
    group_order: 1,
    kind: ValueKind::Choice(&RECEIVE_MODE_OPTIONS),
    default: DefaultValue::ReceiveMode(ReceiveMode::Normal),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::DesktopOnly(
        "許可リストや Bot 設定と一体のため、PC の DiToVR の設定で変更します。",
    ),
};

const THEME_SPEC: SettingSpec = SettingSpec {
    key: SettingKey::Theme,
    id: "theme",
    json_key: "THEME",
    label: "外観テーマ",
    description: "デスクトップ画面の配色（ライト／ダーク）を切り替えます。",
    group: None,
    group_order: 0,
    kind: ValueKind::Choice(&THEME_OPTIONS),
    default: DefaultValue::Theme(ThemePreference::System),
    enable_condition: None,
    apply: ApplyKind::RestartReceivers,
    vr: VrAccess::DesktopOnly("デスクトップ画面の右上のライト／ダーク切替トグルで設定します。"),
};

impl SettingKey {
    /// Complete ordered list of all 30 user-editable schema settings.
    pub const ALL: [Self; 30] = [
        Self::OverlayMode,
        Self::OverlayAnchor,
        Self::OverlayX,
        Self::OverlayY,
        Self::OverlayZ,
        Self::OverlayDistanceM,
        Self::OverlayWidthM,
        Self::OverlayScale,
        Self::OverlayRotationDeg,
        Self::OverlayOpacity,
        Self::NotificationSoundOnly,
        Self::NotificationVolume,
        Self::NotificationTimeout,
        Self::MaxTitleLength,
        Self::MaxContentLength,
        Self::XsOverlayRecovery,
        Self::XsOverlayRecoveryOnlyWhileSteamVr,
        Self::XsOverlayRecoveryDelaySecs,
        Self::XsOverlayRecoveryMaxRestarts,
        Self::AutoExitWithVr,
        Self::ClientId,
        Self::ClientSecret,
        Self::RedirectUri,
        Self::BotToken,
        Self::BotGuildId,
        Self::BotUserId,
        Self::WhitelistChannelIds,
        Self::NotificationSound,
        Self::ReceiveMode,
        Self::Theme,
    ];

    /// Ordered numeric placement settings shared between the VR page and Desktop placement section.
    pub const OVERLAY_PLACEMENT_NUMBERS: [Self; 8] = [
        Self::OverlayX,
        Self::OverlayY,
        Self::OverlayZ,
        Self::OverlayDistanceM,
        Self::OverlayWidthM,
        Self::OverlayScale,
        Self::OverlayRotationDeg,
        Self::OverlayOpacity,
    ];

    /// XSOverlay recovery policy settings applied live without restarting receivers.
    pub const RECOVERY: [Self; 4] = [
        Self::XsOverlayRecovery,
        Self::XsOverlayRecoveryOnlyWhileSteamVr,
        Self::XsOverlayRecoveryDelaySecs,
        Self::XsOverlayRecoveryMaxRestarts,
    ];

    /// All 10 settings restricted to the Desktop UI with VR explanations.
    pub const DESKTOP_ONLY: [Self; 10] = [
        Self::ClientId,
        Self::ClientSecret,
        Self::RedirectUri,
        Self::BotToken,
        Self::BotGuildId,
        Self::BotUserId,
        Self::WhitelistChannelIds,
        Self::NotificationSound,
        Self::ReceiveMode,
        Self::Theme,
    ];

    pub const fn spec(self) -> &'static SettingSpec {
        spec(self)
    }

    pub const fn group(self) -> Option<SettingGroup> {
        self.spec().group
    }

    pub const fn group_order(self) -> u8 {
        self.spec().group_order
    }

    pub const fn number_spec(self) -> NumberSpec {
        match self.spec().kind {
            ValueKind::Number(number) => number,
            _ => panic!("SettingKey::number_spec called on non-numeric setting"),
        }
    }

    pub const fn default_f64(self) -> f64 {
        match self.spec().default {
            DefaultValue::Number(value) => value,
            _ => panic!("SettingKey::default_f64 called on non-numeric setting"),
        }
    }

    pub const fn default_bool(self) -> bool {
        match self.spec().default {
            DefaultValue::Bool(value) => value,
            _ => panic!("SettingKey::default_bool called on non-bool setting"),
        }
    }

    pub const fn default_usize(self) -> usize {
        self.default_f64() as usize
    }

    pub const fn default_u32(self) -> u32 {
        self.default_f64() as u32
    }

    pub const fn default_text(self) -> &'static str {
        match self.spec().default {
            DefaultValue::Text(value) => value,
            _ => panic!("SettingKey::default_text called on non-text setting"),
        }
    }

    /// Return the numeric field value from `Config` in `Config` units.
    pub fn number_from_config(self, config: &Config) -> Option<f64> {
        match self {
            Self::OverlayX => Some(config.overlay_x),
            Self::OverlayY => Some(config.overlay_y),
            Self::OverlayZ => Some(config.overlay_z),
            Self::OverlayDistanceM => Some(config.overlay_distance_m),
            Self::OverlayWidthM => Some(config.overlay_width_m),
            Self::OverlayScale => Some(config.overlay_scale),
            Self::OverlayRotationDeg => Some(config.overlay_rotation_deg),
            Self::OverlayOpacity => Some(config.overlay_opacity),
            Self::NotificationVolume => Some(config.notification_volume),
            Self::NotificationTimeout => Some(config.notification_timeout),
            Self::MaxTitleLength => Some(config.max_title_length as f64),
            Self::MaxContentLength => Some(config.max_content_length as f64),
            Self::XsOverlayRecoveryDelaySecs => {
                Some(f64::from(config.xsoverlay_recovery_delay_secs))
            }
            Self::XsOverlayRecoveryMaxRestarts => {
                Some(f64::from(config.xsoverlay_recovery_max_restarts))
            }
            Self::OverlayMode
            | Self::OverlayAnchor
            | Self::NotificationSoundOnly
            | Self::XsOverlayRecovery
            | Self::XsOverlayRecoveryOnlyWhileSteamVr
            | Self::AutoExitWithVr
            | Self::ClientId
            | Self::ClientSecret
            | Self::RedirectUri
            | Self::BotToken
            | Self::BotGuildId
            | Self::BotUserId
            | Self::WhitelistChannelIds
            | Self::NotificationSound
            | Self::ReceiveMode
            | Self::Theme => None,
        }
    }
}

/// Look up the static specification for a setting key.
pub const fn spec(key: SettingKey) -> &'static SettingSpec {
    match key {
        SettingKey::OverlayMode => &OVERLAY_MODE_SPEC,
        SettingKey::OverlayAnchor => &OVERLAY_ANCHOR_SPEC,
        SettingKey::OverlayX => &OVERLAY_X_SPEC,
        SettingKey::OverlayY => &OVERLAY_Y_SPEC,
        SettingKey::OverlayZ => &OVERLAY_Z_SPEC,
        SettingKey::OverlayDistanceM => &OVERLAY_DISTANCE_M_SPEC,
        SettingKey::OverlayWidthM => &OVERLAY_WIDTH_M_SPEC,
        SettingKey::OverlayScale => &OVERLAY_SCALE_SPEC,
        SettingKey::OverlayRotationDeg => &OVERLAY_ROTATION_DEG_SPEC,
        SettingKey::OverlayOpacity => &OVERLAY_OPACITY_SPEC,
        SettingKey::NotificationSoundOnly => &NOTIFICATION_SOUND_ONLY_SPEC,
        SettingKey::NotificationVolume => &NOTIFICATION_VOLUME_SPEC,
        SettingKey::NotificationTimeout => &NOTIFICATION_TIMEOUT_SPEC,
        SettingKey::MaxTitleLength => &MAX_TITLE_LENGTH_SPEC,
        SettingKey::MaxContentLength => &MAX_CONTENT_LENGTH_SPEC,
        SettingKey::XsOverlayRecovery => &XSOVERLAY_RECOVERY_SPEC,
        SettingKey::XsOverlayRecoveryOnlyWhileSteamVr => {
            &XSOVERLAY_RECOVERY_ONLY_WHILE_STEAMVR_SPEC
        }
        SettingKey::XsOverlayRecoveryDelaySecs => &XSOVERLAY_RECOVERY_DELAY_SECS_SPEC,
        SettingKey::XsOverlayRecoveryMaxRestarts => &XSOVERLAY_RECOVERY_MAX_RESTARTS_SPEC,
        SettingKey::AutoExitWithVr => &AUTO_EXIT_WITH_VR_SPEC,
        SettingKey::ClientId => &CLIENT_ID_SPEC,
        SettingKey::ClientSecret => &CLIENT_SECRET_SPEC,
        SettingKey::RedirectUri => &REDIRECT_URI_SPEC,
        SettingKey::BotToken => &BOT_TOKEN_SPEC,
        SettingKey::BotGuildId => &BOT_GUILD_ID_SPEC,
        SettingKey::BotUserId => &BOT_USER_ID_SPEC,
        SettingKey::WhitelistChannelIds => &WHITELIST_CHANNEL_IDS_SPEC,
        SettingKey::NotificationSound => &NOTIFICATION_SOUND_SPEC,
        SettingKey::ReceiveMode => &RECEIVE_MODE_SPEC,
        SettingKey::Theme => &THEME_SPEC,
    }
}

/// Copy one schema-defined setting field from `source` to `target`.
pub fn copy_setting(key: SettingKey, source: &Config, target: &mut Config) {
    match key {
        SettingKey::OverlayMode => target.overlay_mode = source.overlay_mode,
        SettingKey::OverlayAnchor => target.overlay_anchor = source.overlay_anchor,
        SettingKey::OverlayX => target.overlay_x = source.overlay_x,
        SettingKey::OverlayY => target.overlay_y = source.overlay_y,
        SettingKey::OverlayZ => target.overlay_z = source.overlay_z,
        SettingKey::OverlayDistanceM => target.overlay_distance_m = source.overlay_distance_m,
        SettingKey::OverlayWidthM => target.overlay_width_m = source.overlay_width_m,
        SettingKey::OverlayScale => target.overlay_scale = source.overlay_scale,
        SettingKey::OverlayRotationDeg => target.overlay_rotation_deg = source.overlay_rotation_deg,
        SettingKey::OverlayOpacity => target.overlay_opacity = source.overlay_opacity,
        SettingKey::NotificationSoundOnly => {
            target.notification_sound_only = source.notification_sound_only;
        }
        SettingKey::NotificationVolume => target.notification_volume = source.notification_volume,
        SettingKey::NotificationTimeout => {
            target.notification_timeout = source.notification_timeout
        }
        SettingKey::MaxTitleLength => target.max_title_length = source.max_title_length,
        SettingKey::MaxContentLength => target.max_content_length = source.max_content_length,
        SettingKey::XsOverlayRecovery => target.xsoverlay_recovery = source.xsoverlay_recovery,
        SettingKey::XsOverlayRecoveryOnlyWhileSteamVr => {
            target.xsoverlay_recovery_only_while_steamvr =
                source.xsoverlay_recovery_only_while_steamvr;
        }
        SettingKey::XsOverlayRecoveryDelaySecs => {
            target.xsoverlay_recovery_delay_secs = source.xsoverlay_recovery_delay_secs;
        }
        SettingKey::XsOverlayRecoveryMaxRestarts => {
            target.xsoverlay_recovery_max_restarts = source.xsoverlay_recovery_max_restarts;
        }
        SettingKey::AutoExitWithVr => target.auto_exit_with_vr = source.auto_exit_with_vr,
        SettingKey::ClientId => target.client_id.clone_from(&source.client_id),
        SettingKey::ClientSecret => target.client_secret.clone_from(&source.client_secret),
        SettingKey::RedirectUri => target.redirect_uri.clone_from(&source.redirect_uri),
        SettingKey::BotToken => target.bot_token.clone_from(&source.bot_token),
        SettingKey::BotGuildId => target.bot_guild_id.clone_from(&source.bot_guild_id),
        SettingKey::BotUserId => target.bot_user_id.clone_from(&source.bot_user_id),
        SettingKey::WhitelistChannelIds => {
            target
                .whitelist_channel_ids
                .clone_from(&source.whitelist_channel_ids);
        }
        SettingKey::NotificationSound => {
            target
                .notification_sound
                .clone_from(&source.notification_sound);
        }
        SettingKey::ReceiveMode => target.receive_mode = source.receive_mode,
        SettingKey::Theme => target.theme = source.theme,
    }
}

/// Returns true when every difference between `previous` and `next` is an [`ApplyKind::Live`]
/// schema setting (ignoring OAuth tokens refreshed in the background).
pub fn only_live_changed(previous: &Config, next: &Config) -> bool {
    only_changed(previous, next, |apply| apply == ApplyKind::Live)
}

/// Returns true when saving `next` over `previous` can keep the running notification receivers:
/// every difference is applied live or only switches the overlay route.
pub fn receivers_unchanged(previous: &Config, next: &Config) -> bool {
    only_changed(previous, next, |apply| apply != ApplyKind::RestartReceivers)
}

fn only_changed(previous: &Config, next: &Config, allowed: impl Fn(ApplyKind) -> bool) -> bool {
    let mut expected = previous.clone();
    for key in SettingKey::ALL {
        if allowed(spec(key).apply) {
            copy_setting(key, next, &mut expected);
        }
    }
    // The running notifier can refresh these independently of the settings view.
    expected.access_token.clone_from(&next.access_token);
    expected.refresh_token.clone_from(&next.refresh_token);
    expected == *next
}

/// Returns true when at least one recovery policy field changed and no non-recovery field changed.
pub fn only_recovery_changed(previous: &Config, next: &Config) -> bool {
    let mut expected = previous.clone();
    for key in SettingKey::RECOVERY {
        copy_setting(key, next, &mut expected);
    }
    if expected == *previous {
        return false;
    }
    // The running notifier can refresh these independently of the settings view.
    expected.access_token.clone_from(&next.access_token);
    expected.refresh_token.clone_from(&next.refresh_token);
    expected == *next
}

pub const fn default_overlay_mode() -> OverlayMode {
    match OVERLAY_MODE_SPEC.default {
        DefaultValue::OverlayMode(mode) => mode,
        _ => OverlayMode::Xsoverlay,
    }
}

pub const fn default_overlay_anchor() -> OverlayAnchor {
    match OVERLAY_ANCHOR_SPEC.default {
        DefaultValue::OverlayAnchor(anchor) => anchor,
        _ => OverlayAnchor::Hmd,
    }
}

pub const fn default_receive_mode() -> ReceiveMode {
    match RECEIVE_MODE_SPEC.default {
        DefaultValue::ReceiveMode(mode) => mode,
        _ => ReceiveMode::Normal,
    }
}

pub const fn default_theme() -> ThemePreference {
    match THEME_SPEC.default {
        DefaultValue::Theme(theme) => theme,
        _ => ThemePreference::System,
    }
}

pub const fn overlay_mode_label(mode: OverlayMode) -> &'static str {
    let mut i = 0;
    while i < OVERLAY_MODE_OPTIONS.len() {
        if let ChoiceValue::OverlayMode(candidate) = OVERLAY_MODE_OPTIONS[i].value {
            if candidate as u8 == mode as u8 {
                return OVERLAY_MODE_OPTIONS[i].label;
            }
        }
        i += 1;
    }
    OVERLAY_MODE_OPTIONS[0].label
}

pub const fn overlay_anchor_label(anchor: OverlayAnchor) -> &'static str {
    let mut i = 0;
    while i < OVERLAY_ANCHOR_OPTIONS.len() {
        if let ChoiceValue::OverlayAnchor(candidate) = OVERLAY_ANCHOR_OPTIONS[i].value {
            if candidate as u8 == anchor as u8 {
                return OVERLAY_ANCHOR_OPTIONS[i].label;
            }
        }
        i += 1;
    }
    OVERLAY_ANCHOR_OPTIONS[0].label
}

pub const fn notification_sound_only_label(sound_only: bool) -> &'static str {
    let mut i = 0;
    while i < NOTIFICATION_SOUND_ONLY_OPTIONS.len() {
        if let ChoiceValue::Bool(candidate) = NOTIFICATION_SOUND_ONLY_OPTIONS[i].value {
            if candidate == sound_only {
                return NOTIFICATION_SOUND_ONLY_OPTIONS[i].label;
            }
        }
        i += 1;
    }
    NOTIFICATION_SOUND_ONLY_OPTIONS[0].label
}

pub const fn overlay_mode_index(mode: OverlayMode) -> usize {
    let mut i = 0;
    while i < OVERLAY_MODE_OPTIONS.len() {
        if let ChoiceValue::OverlayMode(candidate) = OVERLAY_MODE_OPTIONS[i].value {
            if candidate as u8 == mode as u8 {
                return i;
            }
        }
        i += 1;
    }
    0
}

pub const fn overlay_mode_from_index(index: usize) -> OverlayMode {
    let idx = if index < OVERLAY_MODE_OPTIONS.len() {
        index
    } else {
        0
    };
    match OVERLAY_MODE_OPTIONS[idx].value {
        ChoiceValue::OverlayMode(mode) => mode,
        _ => OverlayMode::Xsoverlay,
    }
}

pub const fn overlay_anchor_index(anchor: OverlayAnchor) -> usize {
    let mut i = 0;
    while i < OVERLAY_ANCHOR_OPTIONS.len() {
        if let ChoiceValue::OverlayAnchor(candidate) = OVERLAY_ANCHOR_OPTIONS[i].value {
            if candidate as u8 == anchor as u8 {
                return i;
            }
        }
        i += 1;
    }
    0
}

pub const fn overlay_anchor_from_index(index: usize) -> OverlayAnchor {
    let idx = if index < OVERLAY_ANCHOR_OPTIONS.len() {
        index
    } else {
        0
    };
    match OVERLAY_ANCHOR_OPTIONS[idx].value {
        ChoiceValue::OverlayAnchor(anchor) => anchor,
        _ => OverlayAnchor::Hmd,
    }
}

pub const fn receive_mode_index(mode: ReceiveMode) -> usize {
    let mut i = 0;
    while i < RECEIVE_MODE_OPTIONS.len() {
        if let ChoiceValue::ReceiveMode(candidate) = RECEIVE_MODE_OPTIONS[i].value {
            if candidate as u8 == mode as u8 {
                return i;
            }
        }
        i += 1;
    }
    0
}

pub const fn receive_mode_from_index(index: usize) -> ReceiveMode {
    let idx = if index < RECEIVE_MODE_OPTIONS.len() {
        index
    } else {
        0
    };
    match RECEIVE_MODE_OPTIONS[idx].value {
        ChoiceValue::ReceiveMode(mode) => mode,
        _ => ReceiveMode::Normal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn valid_config() -> Config {
        Config {
            client_id: "123456789".into(),
            client_secret: "test-secret".into(),
            ..Config::default()
        }
    }

    fn set_numeric(config: &mut Config, key: SettingKey, value: f64) {
        match key {
            SettingKey::OverlayX => config.overlay_x = value,
            SettingKey::OverlayY => config.overlay_y = value,
            SettingKey::OverlayZ => config.overlay_z = value,
            SettingKey::OverlayDistanceM => config.overlay_distance_m = value,
            SettingKey::OverlayWidthM => config.overlay_width_m = value,
            SettingKey::OverlayScale => config.overlay_scale = value,
            SettingKey::OverlayRotationDeg => config.overlay_rotation_deg = value,
            SettingKey::OverlayOpacity => config.overlay_opacity = value,
            SettingKey::NotificationVolume => config.notification_volume = value,
            SettingKey::NotificationTimeout => config.notification_timeout = value,
            SettingKey::MaxTitleLength => config.max_title_length = value as usize,
            SettingKey::MaxContentLength => config.max_content_length = value as usize,
            SettingKey::XsOverlayRecoveryDelaySecs => {
                config.xsoverlay_recovery_delay_secs = value as u32;
            }
            SettingKey::XsOverlayRecoveryMaxRestarts => {
                config.xsoverlay_recovery_max_restarts = value as u32;
            }
            other => panic!("set_numeric called on non-numeric setting {other:?}"),
        }
    }

    #[test]
    fn schema_keys_and_metadata_are_unique_and_non_empty() {
        let mut ids = HashSet::new();
        let mut json_keys = HashSet::new();
        let mut labels = HashSet::new();
        for key in SettingKey::ALL {
            let s = spec(key);
            assert_eq!(s.key, key);
            assert!(!s.id.is_empty());
            assert!(!s.json_key.is_empty());
            assert!(!s.label.is_empty());
            assert!(!s.description.is_empty());
            assert!(ids.insert(s.id), "duplicate id: {}", s.id);
            assert!(
                json_keys.insert(s.json_key),
                "duplicate json_key: {}",
                s.json_key
            );
            assert!(labels.insert(s.label), "duplicate label: {}", s.label);
        }
    }

    #[test]
    fn schema_defaults_match_config_default() {
        let config = Config::default();
        for key in SettingKey::ALL {
            let s = spec(key);
            match (key, s.default) {
                (SettingKey::OverlayMode, DefaultValue::OverlayMode(mode)) => {
                    assert_eq!(config.overlay_mode, mode);
                }
                (SettingKey::OverlayAnchor, DefaultValue::OverlayAnchor(anchor)) => {
                    assert_eq!(config.overlay_anchor, anchor);
                }
                (SettingKey::ReceiveMode, DefaultValue::ReceiveMode(mode)) => {
                    assert_eq!(config.receive_mode, mode);
                }
                (SettingKey::Theme, DefaultValue::Theme(theme)) => {
                    assert_eq!(config.theme, theme);
                }
                (SettingKey::NotificationSoundOnly, DefaultValue::Bool(expected)) => {
                    assert_eq!(config.notification_sound_only, expected);
                }
                (SettingKey::XsOverlayRecovery, DefaultValue::Bool(expected)) => {
                    assert_eq!(config.xsoverlay_recovery, expected);
                }
                (SettingKey::XsOverlayRecoveryOnlyWhileSteamVr, DefaultValue::Bool(expected)) => {
                    assert_eq!(config.xsoverlay_recovery_only_while_steamvr, expected);
                }
                (SettingKey::AutoExitWithVr, DefaultValue::Bool(expected)) => {
                    assert_eq!(config.auto_exit_with_vr, expected);
                }
                (SettingKey::ClientId, DefaultValue::Text(expected)) => {
                    assert_eq!(config.client_id, expected);
                }
                (SettingKey::ClientSecret, DefaultValue::Text(expected)) => {
                    assert_eq!(config.client_secret, expected);
                }
                (SettingKey::RedirectUri, DefaultValue::Text(expected)) => {
                    assert_eq!(config.redirect_uri, expected);
                }
                (SettingKey::BotToken, DefaultValue::Text(expected)) => {
                    assert_eq!(config.bot_token, expected);
                }
                (SettingKey::BotGuildId, DefaultValue::Text(expected)) => {
                    assert_eq!(config.bot_guild_id, expected);
                }
                (SettingKey::BotUserId, DefaultValue::Text(expected)) => {
                    assert_eq!(config.bot_user_id, expected);
                }
                (SettingKey::NotificationSound, DefaultValue::Text(expected)) => {
                    assert_eq!(config.notification_sound, expected);
                }
                (SettingKey::WhitelistChannelIds, DefaultValue::EmptyList) => {
                    assert!(config.whitelist_channel_ids.is_empty());
                }
                (numeric, DefaultValue::Number(expected)) => {
                    let actual = numeric.number_from_config(&config).unwrap();
                    assert_eq!(actual, expected, "default mismatch for {numeric:?}");
                    assert!(numeric.number_spec().contains_config(actual));
                }
                other => panic!("unexpected default mapping: {other:?}"),
            }
        }
    }

    #[test]
    fn schema_ranges_match_config_validate_inside_and_outside_bounds() {
        for key in SettingKey::ALL {
            let Some(number) = spec(key).number() else {
                continue;
            };
            let is_integer = matches!(
                key,
                SettingKey::MaxTitleLength
                    | SettingKey::MaxContentLength
                    | SettingKey::XsOverlayRecoveryDelaySecs
                    | SettingKey::XsOverlayRecoveryMaxRestarts
            );
            let mut config = valid_config();
            for inside in [
                number.config_min(),
                number.config_max(),
                key.default_f64(),
                number.step_clamped_config(number.config_min(), 1),
                number.step_clamped_config(number.config_max(), -1),
            ] {
                set_numeric(&mut config, key, inside);
                assert!(
                    number.contains_config(inside),
                    "{key:?} value {inside} should be inside schema range"
                );
                assert!(
                    config.validate().is_ok(),
                    "{key:?} value {inside} should pass Config::validate()"
                );
            }
            let outside_values: Vec<f64> = if is_integer {
                vec![number.config_min() - 1.0, number.config_max() + 1.0]
            } else {
                vec![
                    number.config_min() - 0.001,
                    number.config_max() + 0.001,
                    f64::NAN,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                ]
            };
            for outside in outside_values {
                set_numeric(&mut config, key, outside);
                assert!(
                    !number.contains_config(outside),
                    "{key:?} value {outside} should be outside schema range"
                );
                assert_eq!(
                    config.validate().unwrap_err(),
                    number.validation_error,
                    "{key:?} value {outside} should fail Config::validate() with schema error"
                );
            }
        }
    }

    #[test]
    fn schema_choices_round_trip_labels_and_indices() {
        for (i, option) in OVERLAY_MODE_OPTIONS.iter().enumerate() {
            let ChoiceValue::OverlayMode(mode) = option.value else {
                panic!("expected OverlayMode");
            };
            assert_eq!(overlay_mode_index(mode), i);
            assert_eq!(overlay_mode_from_index(i), mode);
            assert_eq!(overlay_mode_label(mode), option.label);
            assert!(!option.description.is_empty());
        }
        for (i, option) in OVERLAY_ANCHOR_OPTIONS.iter().enumerate() {
            let ChoiceValue::OverlayAnchor(anchor) = option.value else {
                panic!("expected OverlayAnchor");
            };
            assert_eq!(overlay_anchor_index(anchor), i);
            assert_eq!(overlay_anchor_from_index(i), anchor);
            assert_eq!(overlay_anchor_label(anchor), option.label);
            assert!(!option.description.is_empty());
        }
        for option in NOTIFICATION_SOUND_ONLY_OPTIONS {
            let ChoiceValue::Bool(value) = option.value else {
                panic!("expected Bool");
            };
            assert_eq!(notification_sound_only_label(value), option.label);
            assert!(!option.description.is_empty());
        }
        for (i, option) in RECEIVE_MODE_OPTIONS.iter().enumerate() {
            let ChoiceValue::ReceiveMode(mode) = option.value else {
                panic!("expected ReceiveMode");
            };
            assert_eq!(receive_mode_index(mode), i);
            assert_eq!(receive_mode_from_index(i), mode);
            assert!(!option.label.is_empty());
            assert!(!option.description.is_empty());
        }
    }

    #[test]
    fn sound_only_enable_condition_matches_config_validate() {
        let condition = spec(SettingKey::NotificationSoundOnly)
            .enable_condition
            .expect("notification_sound_only must define an EnableCondition");
        assert!(!condition.disabled_reason().is_empty());
        assert!(condition.check_audible(true, 0.5).is_ok());
        assert_eq!(
            condition.check_audible(false, 0.5).unwrap_err(),
            condition.validation_error()
        );
        assert_eq!(
            condition.check_audible(true, 0.0).unwrap_err(),
            condition.validation_error()
        );

        let mut cfg = valid_config();
        cfg.notification_sound_only = true;
        assert_eq!(cfg.validate().unwrap_err(), condition.validation_error());
    }

    #[test]
    fn only_live_changed_tracks_apply_kind_live_for_every_setting() {
        let base = valid_config();
        assert!(only_live_changed(&base, &base));

        for key in SettingKey::ALL {
            let mut changed = base.clone();
            match key {
                SettingKey::OverlayMode => changed.overlay_mode = OverlayMode::Native,
                SettingKey::OverlayAnchor => changed.overlay_anchor = OverlayAnchor::Left,
                SettingKey::OverlayX => changed.overlay_x = 0.25,
                SettingKey::OverlayY => changed.overlay_y = 0.25,
                SettingKey::OverlayZ => changed.overlay_z = 0.25,
                SettingKey::OverlayDistanceM => changed.overlay_distance_m = 1.5,
                SettingKey::OverlayWidthM => changed.overlay_width_m = 0.75,
                SettingKey::OverlayScale => changed.overlay_scale = 1.2,
                SettingKey::OverlayRotationDeg => changed.overlay_rotation_deg = 15.0,
                SettingKey::OverlayOpacity => changed.overlay_opacity = 0.8,
                SettingKey::NotificationSoundOnly => changed.notification_sound_only = true,
                SettingKey::NotificationVolume => changed.notification_volume = 0.5,
                SettingKey::NotificationTimeout => changed.notification_timeout = 9.0,
                SettingKey::MaxTitleLength => changed.max_title_length = 45,
                SettingKey::MaxContentLength => changed.max_content_length = 90,
                SettingKey::XsOverlayRecovery => changed.xsoverlay_recovery = true,
                SettingKey::XsOverlayRecoveryOnlyWhileSteamVr => {
                    changed.xsoverlay_recovery_only_while_steamvr = false;
                }
                SettingKey::XsOverlayRecoveryDelaySecs => {
                    changed.xsoverlay_recovery_delay_secs = 20
                }
                SettingKey::XsOverlayRecoveryMaxRestarts => {
                    changed.xsoverlay_recovery_max_restarts = 5;
                }
                SettingKey::AutoExitWithVr => changed.auto_exit_with_vr = false,
                SettingKey::ClientId => changed.client_id = "999".into(),
                SettingKey::ClientSecret => changed.client_secret = "other-secret".into(),
                SettingKey::RedirectUri => changed.redirect_uri = "https://example.com/cb".into(),
                SettingKey::BotToken => changed.bot_token = "bot-token".into(),
                SettingKey::BotGuildId => changed.bot_guild_id = "100".into(),
                SettingKey::BotUserId => changed.bot_user_id = "200".into(),
                SettingKey::WhitelistChannelIds => {
                    changed.whitelist_channel_ids = vec!["12345".into()];
                }
                SettingKey::NotificationSound => changed.notification_sound = "default".into(),
                SettingKey::ReceiveMode => changed.receive_mode = ReceiveMode::Whitelist,
                SettingKey::Theme => changed.theme = ThemePreference::Dark,
            }
            let expected_live = spec(key).apply == ApplyKind::Live;
            assert_eq!(
                only_live_changed(&base, &changed),
                expected_live,
                "only_live_changed mismatch for {key:?}"
            );
            let expected_kept = expected_live || key == SettingKey::OverlayMode;
            assert_eq!(
                receivers_unchanged(&base, &changed),
                expected_kept,
                "receivers_unchanged mismatch for {key:?}"
            );
        }
    }

    #[test]
    fn number_input_formatting_preserves_custom_precision_and_normalizes_neg_zero() {
        let x = SettingKey::OverlayX.number_spec();
        assert_eq!(x.format_input(-0.0), "0.00");
        assert_eq!(x.format_input(0.25), "0.25");
        assert_eq!(x.format_input(0.125), "0.125");
        let timeout = SettingKey::NotificationTimeout.number_spec();
        assert_eq!(timeout.format_input(5.0), "5");
        assert_eq!(timeout.format_input(5.5), "5.5");
        assert_eq!(
            SettingKey::NotificationVolume.number_spec().format_range(),
            "0〜100%"
        );
        assert_eq!(
            SettingKey::MaxTitleLength.number_spec().format_range(),
            "10〜200文字"
        );
        assert_eq!(
            SettingKey::XsOverlayRecoveryMaxRestarts
                .number_spec()
                .format_range(),
            "1〜10回"
        );
    }

    #[test]
    fn stage_s2_schema_covers_all_thirty_settings_with_live_timeout_and_desktop_only_reasons() {
        assert_eq!(
            SettingKey::ALL.len(),
            30,
            "Stage S2 requires all 30 user-editable Config settings in schema"
        );
        let vr_editable = SettingKey::ALL
            .iter()
            .filter(|&&k| matches!(spec(k).vr, VrAccess::Editable))
            .count();
        let desktop_only: Vec<_> = SettingKey::ALL
            .iter()
            .copied()
            .filter(|&k| matches!(spec(k).vr, VrAccess::DesktopOnly(reason) if !reason.is_empty()))
            .collect();
        assert_eq!(vr_editable, 20);
        assert_eq!(desktop_only.len(), 10);
        assert_eq!(desktop_only.as_slice(), &SettingKey::DESKTOP_ONLY);
        assert_eq!(spec(SettingKey::NotificationTimeout).apply, ApplyKind::Live);
    }

    #[test]
    fn setting_groups_partition_all_thirty_settings_in_declared_order() {
        let mut seen = HashSet::new();
        for group in SettingGroup::ALL {
            assert!(!group.label().is_empty());
            assert_ne!(
                group.label(),
                "その他",
                "SettingGroup::Other must not exist"
            );
            assert!(!group.description().is_empty());
            let keys = group.keys();
            assert!(!keys.is_empty(), "group {group:?} must not be empty");
            for (index, &key) in keys.iter().enumerate() {
                let s = spec(key);
                assert_eq!(s.group, Some(group), "group mismatch for {key:?}");
                assert_eq!(
                    s.group_order as usize, index,
                    "group_order mismatch for {key:?}"
                );
                assert!(seen.insert(key), "duplicate key {key:?} across groups");
            }
        }
        let ungrouped: Vec<SettingKey> = SettingKey::ALL
            .into_iter()
            .filter(|key| spec(*key).group.is_none())
            .collect();
        assert_eq!(ungrouped, vec![SettingKey::Theme]);
        assert!(matches!(
            spec(SettingKey::Theme).vr,
            VrAccess::DesktopOnly(reason) if reason.contains("右上")
        ));
        assert_eq!(seen.len() + ungrouped.len(), SettingKey::ALL.len());
        for key in SettingKey::ALL {
            assert!(
                seen.contains(&key) || ungrouped.contains(&key),
                "SettingKey::{key:?} is neither grouped nor explicitly ungrouped"
            );
        }
    }
}

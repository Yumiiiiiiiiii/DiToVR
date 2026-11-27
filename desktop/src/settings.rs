//! スイッチの状態と変更処理、および折りたたみセクション・診断タブの状態管理。
//! デモ用BotとVR連動終了は別の設定として扱う。
use super::*;

#[derive(Clone, Copy)]
pub(super) enum Toggle {
    DemoDiscord,
    DemoOverlay,
    AutoExit,
    ReducedMotion,
    Pause,
    DemoBot,
    Recovery,
    RecoverySteamVrOnly,
}

impl Toggle {
    pub(super) const ALL: [Self; 8] = [
        Self::DemoDiscord,
        Self::DemoOverlay,
        Self::AutoExit,
        Self::ReducedMotion,
        Self::Pause,
        Self::DemoBot,
        Self::Recovery,
        Self::RecoverySteamVrOnly,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum CollapsibleSection {
    NotificationCore,
    SoundCore,
    TextLimits,
    OverlayCore,
    OverlayDetails,
    RecoveryStartupCore,
    RecoveryDetails,
    AppDetails,
}

impl CollapsibleSection {
    pub(super) const ALL: [Self; 8] = [
        Self::NotificationCore,
        Self::SoundCore,
        Self::TextLimits,
        Self::OverlayCore,
        Self::OverlayDetails,
        Self::RecoveryStartupCore,
        Self::RecoveryDetails,
        Self::AppDetails,
    ];

    /// 起動時の既定開閉状態（永続化しない）。
    pub(super) const fn default_open(self) -> bool {
        matches!(
            self,
            Self::NotificationCore
                | Self::SoundCore
                | Self::OverlayCore
                | Self::RecoveryStartupCore
        )
    }

    pub(super) const fn initial_height(self) -> f32 {
        match self {
            Self::NotificationCore => 240.,
            Self::SoundCore => 190.,
            Self::TextLimits => 110.,
            Self::OverlayCore => 120.,
            Self::OverlayDetails => 380.,
            Self::RecoveryStartupCore => 150.,
            Self::RecoveryDetails => 340.,
            Self::AppDetails => 260.,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CollapsibleState {
    open: [bool; CollapsibleSection::ALL.len()],
}

impl Default for CollapsibleState {
    fn default() -> Self {
        Self {
            open: CollapsibleSection::ALL.map(CollapsibleSection::default_open),
        }
    }
}

impl CollapsibleState {
    pub(super) fn is_open(&self, section: CollapsibleSection) -> bool {
        self.open[section as usize]
    }

    pub(super) fn toggle(&mut self, section: CollapsibleSection) -> bool {
        let slot = &mut self.open[section as usize];
        *slot = !*slot;
        *slot
    }

    /// 閉じているセクション内に未保存の変更がある場合だけバッジを表示する。
    pub(super) fn shows_dirty_badge(&self, section: CollapsibleSection, dirty: bool) -> bool {
        dirty && !self.is_open(section)
    }
}

/// 動作設定タブ末尾に配置するアプリ終了ボタンのラベル（トレイ利用不可時の出口を兼ねる）。
pub(super) const BEHAVIOR_QUIT_LABEL: &str = "終了";

/// 診断タブに表示する項目。通常項目と開発用項目（`--dev` / `DITOVR_DEV=1`）を明確に分離する。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiagnosticsItem {
    ConnectionStatus,
    NotificationCounts,
    LatestStatus,
    DevBuildInfo,
    DevStorageAndNetwork,
    DevAnimationState,
    DevRenderTiming,
    DevOverlayTrace,
    DevDetailedCounts,
    DevReceiveTest,
    DevWindowSize,
}

impl DiagnosticsItem {
    pub(super) const NORMAL: [Self; 3] = [
        Self::ConnectionStatus,
        Self::NotificationCounts,
        Self::LatestStatus,
    ];

    pub(super) const DEV: [Self; 8] = [
        Self::DevBuildInfo,
        Self::DevStorageAndNetwork,
        Self::DevAnimationState,
        Self::DevRenderTiming,
        Self::DevOverlayTrace,
        Self::DevDetailedCounts,
        Self::DevReceiveTest,
        Self::DevWindowSize,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::ConnectionStatus => "接続状態",
            Self::NotificationCounts => "通知の件数",
            Self::LatestStatus => "最新の状態",
            Self::DevBuildInfo => "描画・バージョン",
            Self::DevStorageAndNetwork => "保存先・外部接続",
            Self::DevAnimationState => "アニメーション",
            Self::DevRenderTiming => "描画の計測",
            Self::DevOverlayTrace => "診断トレース",
            Self::DevDetailedCounts => "受信・送信の詳細件数",
            Self::DevReceiveTest => "受信処理をテスト",
            Self::DevWindowSize => "画面サイズの確認",
        }
    }
}

pub(super) fn visible_diagnostics_items(dev_panel: bool) -> Vec<DiagnosticsItem> {
    let mut items = DiagnosticsItem::NORMAL.to_vec();
    if dev_panel {
        items.extend(DiagnosticsItem::DEV);
    }
    items
}

pub(super) fn format_notification_counts(received: u64, sent: u64) -> String {
    format!("受信 {received} 件 / 表示 {sent} 件")
}

pub(super) fn format_detailed_counts(received: u64, sent: u64, tests: u64) -> String {
    format!("実受信 {received} / 実送信 {sent} / テスト検証 {tests}")
}

impl Workspace {
    fn toggle_value(&self, setting: Toggle) -> bool {
        match setting {
            Toggle::DemoDiscord => self.discord,
            Toggle::DemoOverlay => self.overlay,
            Toggle::AutoExit => self.auto_exit,
            Toggle::ReducedMotion => self.reduced,
            Toggle::Pause => self.paused,
            Toggle::DemoBot => self.demo_bot,
            Toggle::Recovery => self.recovery_enabled,
            Toggle::RecoverySteamVrOnly => self.recovery_steamvr_only,
        }
    }

    /// 保存・取り消し・実状態の読み込み後も、つまみの表示を同じ経路で同期する。
    pub(super) fn sync_toggles(&mut self, now: Instant) {
        for setting in Toggle::ALL {
            let value = self.toggle_value(setting);
            self.toggles[setting as usize].set(value as u8 as f32, now, self.reduced);
        }
    }

    pub(super) fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.dark = !self.dark;
        self.theme_swap.set(0., 0., now);
        self.theme_swap.set(1., 0.3, now);
        self.sync_toggles(now);
        theme::apply(self.dark, window, cx);
        cx.notify();
    }

    pub(super) fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        if self.runtime.is_some() {
            self.runtime_action(if self.paused { "connect" } else { "pause" }, cx);
        } else {
            self.paused = !self.paused;
            self.sync_toggles(Instant::now());
            cx.notify();
        }
    }

    pub(super) fn toggle_section(&mut self, section: CollapsibleSection, cx: &mut Context<Self>) {
        let open = self.sections.toggle(section);
        self.section_motions[section as usize].set(
            open as u8 as f32,
            if self.reduced { 0. } else { 0.3 },
            Instant::now(),
        );
        cx.notify();
    }

    pub(super) fn toggle(&self, setting: Toggle, cx: &mut Context<Self>) -> AnyElement {
        let p = self.p();
        let t = self.toggles[setting as usize]
            .value(Instant::now())
            .clamp(0., 1.);
        Button::new(("toggle", setting as usize))
            .ghost()
            .disabled(matches!(setting, Toggle::DemoBot) && !self.details)
            .w(px(36.))
            .h(px(28.))
            .px_0()
            .child(
                div()
                    .w(px(34.))
                    .h(px(20.))
                    .rounded_full()
                    .relative()
                    .bg(rgb(motion::mix(p.input, p.blue, t)))
                    .child(
                        div()
                            .absolute()
                            .top(px(2.))
                            .left(px(2. + t * 14.))
                            .size(px(16.))
                            .rounded_full()
                            .bg(rgb(if self.dark {
                                motion::mix(p.text, p.on_blue, t)
                            } else {
                                0xffffff
                            })),
                    ),
            )
            .on_click(cx.listener(move |this, _, _window, cx| {
                match setting {
                    Toggle::DemoDiscord => this.discord = !this.discord,
                    Toggle::DemoOverlay => this.overlay = !this.overlay,
                    Toggle::AutoExit => this.auto_exit = !this.auto_exit,
                    Toggle::DemoBot => this.demo_bot = !this.demo_bot,
                    Toggle::Recovery => this.recovery_enabled = !this.recovery_enabled,
                    Toggle::RecoverySteamVrOnly => {
                        this.recovery_steamvr_only = !this.recovery_steamvr_only;
                    }
                    Toggle::Pause => {
                        this.toggle_pause(cx);
                        return;
                    }
                    Toggle::ReducedMotion => {
                        this.reduced = !this.reduced;
                        cx.set_global(MotionSettings(this.reduced));
                    }
                }
                let now = Instant::now();
                this.sync_toggles(now);
                if this.reduced {
                    this.nav_motion.finish(now);
                    this.mode_motion.finish(now);
                    this.volume_motion.finish(now);
                    this.panel.finish_movement(now);
                    this.detail_motion.finish();
                    this.file_motion.finish();
                    for motion in &mut this.section_motions {
                        motion.finish();
                    }
                }
                cx.notify();
            }))
            .into_any_element()
    }
}

use ditovr_core::config::{OverlayAnchor, OverlayMode, schema};

pub(super) fn overlay_mode_options() -> &'static [schema::ChoiceOption] {
    &schema::OVERLAY_MODE_OPTIONS
}

pub(super) fn overlay_index(mode: OverlayMode) -> usize {
    schema::overlay_mode_index(mode)
}

pub(super) fn overlay_mode(index: usize) -> OverlayMode {
    schema::overlay_mode_from_index(index)
}

pub(super) fn overlay_anchor_options() -> &'static [schema::ChoiceOption] {
    &schema::OVERLAY_ANCHOR_OPTIONS
}

pub(super) fn overlay_anchor_index(anchor: OverlayAnchor) -> usize {
    schema::overlay_anchor_index(anchor)
}

pub(super) fn overlay_anchor(index: usize) -> OverlayAnchor {
    schema::overlay_anchor_from_index(index)
}

#[cfg(test)]
mod overlay_tests {
    use super::{
        BEHAVIOR_QUIT_LABEL, CollapsibleSection, CollapsibleState, DiagnosticsItem,
        format_detailed_counts, format_notification_counts, overlay_anchor, overlay_anchor_index,
        overlay_anchor_options, overlay_index, overlay_mode, overlay_mode_options,
        visible_diagnostics_items,
    };
    use ditovr_core::config::schema;
    use ditovr_core::vr::overlay_trace::{DiagnosticFlags, resolve_flags};

    #[test]
    fn collapsible_sections_have_expected_defaults_toggle_and_dirty_badge_rules() {
        let mut state = CollapsibleState::default();
        for section in [
            CollapsibleSection::NotificationCore,
            CollapsibleSection::SoundCore,
            CollapsibleSection::OverlayCore,
            CollapsibleSection::RecoveryStartupCore,
        ] {
            assert!(
                state.is_open(section),
                "core section {section:?} must be open by default"
            );
            assert!(
                !state.shows_dirty_badge(section, true),
                "open section {section:?} must not show dirty badge"
            );
        }
        for section in [
            CollapsibleSection::TextLimits,
            CollapsibleSection::OverlayDetails,
            CollapsibleSection::RecoveryDetails,
            CollapsibleSection::AppDetails,
        ] {
            assert!(
                !state.is_open(section),
                "detail section {section:?} must be closed by default"
            );
            assert!(!state.shows_dirty_badge(section, false));
            assert!(state.shows_dirty_badge(section, true));
        }

        // Opening a dirty detail section hides its badge; closing it restores the badge.
        assert!(state.toggle(CollapsibleSection::OverlayDetails));
        assert!(!state.shows_dirty_badge(CollapsibleSection::OverlayDetails, true));
        assert!(!state.toggle(CollapsibleSection::OverlayDetails));
        assert!(state.shows_dirty_badge(CollapsibleSection::OverlayDetails, true));

        // Closing a core section with unsaved changes also surfaces the badge.
        assert!(!state.toggle(CollapsibleSection::NotificationCore));
        assert!(state.shows_dirty_badge(CollapsibleSection::NotificationCore, true));
        assert!(!state.shows_dirty_badge(CollapsibleSection::NotificationCore, false));
    }

    #[test]
    fn diagnostics_tab_hides_dev_items_on_normal_startup_and_gates_them_by_dev_flags() {
        // Normal startup: only user-facing diagnostics appear; no dev items, no quit button.
        let normal_flags = resolve_flags(std::iter::empty::<&str>(), None, None);
        assert_eq!(
            normal_flags,
            DiagnosticFlags {
                dev_panel: false,
                overlay_trace: false,
            }
        );
        let normal_items = visible_diagnostics_items(normal_flags.dev_panel);
        assert_eq!(normal_items, DiagnosticsItem::NORMAL);
        let normal_labels: Vec<&str> = normal_items.iter().map(|i| i.label()).collect();
        assert_eq!(normal_labels, vec!["接続状態", "通知の件数", "最新の状態"]);
        for forbidden in [
            "描画",
            "描画・バージョン",
            "保存・外部接続",
            "保存先・外部接続",
            "アニメーション",
            "受信処理をテスト",
            "画面サイズの確認",
            BEHAVIOR_QUIT_LABEL,
        ] {
            assert!(
                !normal_labels.contains(&forbidden),
                "normal diagnostics tab must not show '{forbidden}'"
            );
        }
        assert_eq!(format_notification_counts(4, 4), "受信 4 件 / 表示 4 件");
        assert_eq!(
            format_detailed_counts(4, 4, 1),
            "実受信 4 / 実送信 4 / テスト検証 1"
        );

        // --dev enables both the dev panel and overlay trace.
        let arg_flags = resolve_flags(["--dev"], None, None);
        assert!(arg_flags.dev_panel && arg_flags.overlay_trace);
        let dev_items = visible_diagnostics_items(arg_flags.dev_panel);
        assert_eq!(
            dev_items.len(),
            DiagnosticsItem::NORMAL.len() + DiagnosticsItem::DEV.len()
        );
        for item in DiagnosticsItem::DEV {
            assert!(dev_items.contains(&item));
        }

        // DITOVR_DEV=1 enables both the dev panel and overlay trace.
        let env_flags = resolve_flags(std::iter::empty::<&str>(), Some("1"), None);
        assert!(env_flags.dev_panel && env_flags.overlay_trace);
        assert_eq!(visible_diagnostics_items(env_flags.dev_panel), dev_items);

        // DITOVR_OVERLAY_TRACE=1 enables overlay trace ONLY; dev panel remains hidden.
        let trace_only = resolve_flags(std::iter::empty::<&str>(), None, Some("1"));
        assert!(!trace_only.dev_panel && trace_only.overlay_trace);
        assert_eq!(
            visible_diagnostics_items(trace_only.dev_panel),
            DiagnosticsItem::NORMAL
        );

        // Quit button moved to the Behavior tab footer.
        assert_eq!(crate::PAGES[crate::PAGE_BEHAVIOR], "動作設定");
        assert_eq!(BEHAVIOR_QUIT_LABEL, "終了");

        // Startup stderr version line and CLI help include the expected metadata and flags.
        let version_line = crate::startup_version_line();
        assert!(version_line.contains(env!("CARGO_PKG_VERSION")));
        assert!(version_line.contains(crate::GPUI_VERSION));
        assert!(version_line.contains(crate::GPUI_COMPONENT_VERSION));
        for token in ["--dev", "DITOVR_DEV=1", "DITOVR_OVERLAY_TRACE=1"] {
            assert!(
                crate::HELP_TEXT.contains(token),
                "HELP_TEXT must document {token}"
            );
        }
    }

    #[test]
    fn selection_saves_and_reloads_as_the_same_mode() {
        let runtime = crate::runtime::Runtime::preview_for_test();
        for (index, option) in overlay_mode_options().iter().enumerate() {
            let schema::ChoiceValue::OverlayMode(mode) = option.value else {
                panic!("expected OverlayMode option");
            };
            let patch = crate::runtime::Patch {
                overlay_mode: Some(overlay_mode(index)),
                ..Default::default()
            };
            assert_eq!(patch.overlay_mode, Some(mode));
            let saved = runtime.execute("save", patch).unwrap();
            assert_eq!(overlay_index(saved.overlay_mode), index);
            assert_eq!(overlay_index(runtime.view().overlay_mode), index);
        }
    }

    #[test]
    fn every_overlay_mode_round_trips_through_selection() {
        for (index, option) in overlay_mode_options().iter().enumerate() {
            let schema::ChoiceValue::OverlayMode(mode) = option.value else {
                panic!("expected OverlayMode option");
            };
            assert_eq!(overlay_index(mode), index);
            assert_eq!(overlay_mode(index), mode);
        }
    }

    #[test]
    fn every_overlay_anchor_round_trips_through_selection_and_save() {
        let runtime = crate::runtime::Runtime::preview_for_test();
        for (index, option) in overlay_anchor_options().iter().enumerate() {
            let schema::ChoiceValue::OverlayAnchor(anchor) = option.value else {
                panic!("expected OverlayAnchor option");
            };
            assert_eq!(overlay_anchor_index(anchor), index);
            assert_eq!(overlay_anchor(index), anchor);
            let saved = runtime
                .execute(
                    "save",
                    crate::runtime::Patch {
                        overlay_anchor: Some(overlay_anchor(index)),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(overlay_anchor_index(saved.overlay_anchor), index);
        }
    }

    struct DesktopSectionSpec {
        page_index: usize,
        tab_label: &'static str,
        group: schema::SettingGroup,
        keys: &'static [schema::SettingKey],
    }

    /// ヘッダー右上の常設コントロールに配置する項目（タブ内には重複配置しない）。
    const DESKTOP_HEADER_KEYS: &[schema::SettingKey] = &[schema::SettingKey::Theme];

    const DESKTOP_SECTIONS: &[DesktopSectionSpec] = &[
        DesktopSectionSpec {
            page_index: crate::PAGE_NOTIFICATION,
            tab_label: "通知",
            group: schema::SettingGroup::Notification,
            keys: &[
                schema::SettingKey::NotificationSoundOnly,
                schema::SettingKey::ReceiveMode,
                schema::SettingKey::NotificationTimeout,
            ],
        },
        DesktopSectionSpec {
            page_index: crate::PAGE_NOTIFICATION,
            tab_label: "通知",
            group: schema::SettingGroup::SoundAndDisplay,
            keys: &[
                schema::SettingKey::NotificationSound,
                schema::SettingKey::NotificationVolume,
                schema::SettingKey::MaxTitleLength,
                schema::SettingKey::MaxContentLength,
            ],
        },
        DesktopSectionSpec {
            page_index: crate::PAGE_OVERLAY,
            tab_label: "オーバーレイ",
            group: schema::SettingGroup::Overlay,
            keys: &[
                schema::SettingKey::OverlayMode,
                schema::SettingKey::OverlayAnchor,
                schema::SettingKey::OverlayX,
                schema::SettingKey::OverlayY,
                schema::SettingKey::OverlayZ,
                schema::SettingKey::OverlayDistanceM,
                schema::SettingKey::OverlayWidthM,
                schema::SettingKey::OverlayScale,
                schema::SettingKey::OverlayRotationDeg,
                schema::SettingKey::OverlayOpacity,
            ],
        },
        DesktopSectionSpec {
            page_index: crate::PAGE_BEHAVIOR,
            tab_label: "動作設定",
            group: schema::SettingGroup::RecoveryAndStartup,
            keys: &[
                schema::SettingKey::XsOverlayRecovery,
                schema::SettingKey::XsOverlayRecoveryOnlyWhileSteamVr,
                schema::SettingKey::XsOverlayRecoveryDelaySecs,
                schema::SettingKey::XsOverlayRecoveryMaxRestarts,
                schema::SettingKey::AutoExitWithVr,
            ],
        },
        DesktopSectionSpec {
            page_index: crate::PAGE_CONNECTIONS,
            tab_label: "接続",
            group: schema::SettingGroup::Connection,
            keys: &[
                schema::SettingKey::ClientId,
                schema::SettingKey::ClientSecret,
                schema::SettingKey::RedirectUri,
                schema::SettingKey::BotToken,
                schema::SettingKey::BotGuildId,
                schema::SettingKey::BotUserId,
                schema::SettingKey::WhitelistChannelIds,
            ],
        },
    ];

    #[test]
    fn desktop_and_vr_expose_every_schema_item_with_matching_labels_and_descriptions() {
        use ditovr_core::vr::settings_page::{SettingId, SettingsPage};

        let mut desktop_keys = Vec::new();
        for &key in DESKTOP_HEADER_KEYS {
            assert_eq!(
                key.group(),
                None,
                "Header-only key {key:?} must not belong to a tab group"
            );
            assert!(
                !desktop_keys.contains(&key),
                "Duplicate schema key {key:?} in Desktop header"
            );
            desktop_keys.push(key);
        }
        for section in DESKTOP_SECTIONS {
            assert_eq!(crate::PAGES[section.page_index], section.tab_label);
            assert_ne!(section.group.label(), "その他");
            for &key in section.keys {
                assert_eq!(
                    key.group(),
                    Some(section.group),
                    "Desktop section for {key:?} disagrees with schema group"
                );
                assert!(
                    !desktop_keys.contains(&key),
                    "Duplicate schema key {key:?} in Desktop tabs"
                );
                desktop_keys.push(key);
            }
        }

        let mut vr_editable_count = 0usize;
        let mut vr_desktop_only_count = 0usize;
        for key in schema::SettingKey::ALL {
            let spec = schema::spec(key);
            assert!(
                desktop_keys.contains(&key),
                "Desktop UI is missing schema key {key:?}"
            );
            match spec.vr {
                schema::VrAccess::Editable => {
                    vr_editable_count += 1;
                    let vr_id = SettingId::ALL
                        .into_iter()
                        .find(|id| id.schema_key() == Some(key))
                        .unwrap_or_else(|| panic!("VR page is missing schema key {key:?}"));
                    let vr_spec = vr_id.spec();
                    assert_eq!(vr_spec.label, spec.label);
                    assert_eq!(vr_spec.description, spec.description);
                }
                schema::VrAccess::DesktopOnly(reason) => {
                    vr_desktop_only_count += 1;
                    assert!(!reason.is_empty(), "DesktopOnly reason missing for {key:?}");
                    assert!(
                        SettingId::ALL
                            .into_iter()
                            .all(|id| id.schema_key() != Some(key)),
                        "DesktopOnly schema key {key:?} must not be interactive in VR"
                    );
                }
            }
        }
        assert_eq!(desktop_keys.len(), schema::SettingKey::ALL.len());
        assert_eq!(vr_editable_count, 20);
        assert_eq!(vr_desktop_only_count, 10);

        let (title, summary, reason) = SettingsPage::pc_only_settings_notice();
        assert!(!title.is_empty());
        assert!(!summary.is_empty());
        assert!(!reason.is_empty());
    }

    #[test]
    fn desktop_and_vr_groups_and_order_match_schema() {
        use ditovr_core::vr::settings_page::{SettingId, SettingsTab};

        // Every schema group's keys match the Desktop section order exactly, with no "その他".
        for group in schema::SettingGroup::ALL {
            assert_ne!(group.label(), "その他");
            let desktop_group_keys: Vec<schema::SettingKey> = DESKTOP_SECTIONS
                .iter()
                .filter(|section| section.group == group)
                .flat_map(|section| section.keys.iter().copied())
                .collect();
            assert_eq!(
                desktop_group_keys,
                group.keys(),
                "Desktop order for group {group:?} drifted from schema"
            );
        }

        // Every VR tab shares the exact tab label, group names, and relative item order with Desktop.
        for vr_tab in SettingsTab::ALL {
            let desktop_page_index = match vr_tab {
                SettingsTab::Notification => crate::PAGE_NOTIFICATION,
                SettingsTab::Overlay => crate::PAGE_OVERLAY,
                SettingsTab::Behavior => crate::PAGE_BEHAVIOR,
            };
            assert_eq!(crate::PAGES[desktop_page_index], vr_tab.label());

            let desktop_editable: Vec<schema::SettingKey> = DESKTOP_SECTIONS
                .iter()
                .filter(|section| section.page_index == desktop_page_index)
                .flat_map(|section| section.keys.iter().copied())
                .filter(|key| matches!(schema::spec(*key).vr, schema::VrAccess::Editable))
                .collect();
            let vr_keys: Vec<schema::SettingKey> = SettingId::ALL
                .into_iter()
                .filter(|id| id.tab() == vr_tab)
                .filter_map(|id| id.schema_key())
                .collect();
            assert_eq!(
                vr_keys, desktop_editable,
                "VR tab {vr_tab:?} item order drifted from Desktop"
            );
        }
    }
}

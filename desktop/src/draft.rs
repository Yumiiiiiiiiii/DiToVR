//! 保存済みの値と編集中の値を比較し、保存欄と取り消しを管理する。
//! Secret・Tokenは複製もDebug／Serializeも行わず、入力の有無だけで変更を判定する。
//! 数値も文字列で比較し、入力途中や不正な値を「未変更」として扱わない。
use super::*;

#[derive(Clone, PartialEq)]
pub(super) struct SettingsDraft {
    sound_only: bool,
    sound: Sound,
    file: Option<PathBuf>,
    volume: f32,
    dark: bool,
    // 「動きを控える」は保存されない表示設定（起動中のみ）なので、未保存の変更には含めない。
    auto_exit: bool,
    recovery_enabled: bool,
    recovery_steamvr_only: bool,
    demo_bot: bool,
    overlay_mode: usize,
    overlay_anchor: usize,
    receive: usize,
    client_id: String,
    allowlist: Vec<String>,
    redirect_uri: String,
    bot_guild: String,
    bot_user: String,
    numbers: Vec<String>,
    overlay_numbers: Vec<String>,
}

fn parse_changed_number(saved: Option<&String>, current: Option<&String>) -> Option<f64> {
    if current != saved {
        current.map(|raw| raw.trim().parse().unwrap_or(f64::NAN))
    } else {
        None
    }
}

fn parse_changed_usize(saved: Option<&String>, current: Option<&String>) -> Option<usize> {
    if current != saved {
        current.map(|raw| raw.trim().parse().unwrap_or(0))
    } else {
        None
    }
}

fn parse_changed_u32(saved: Option<&String>, current: Option<&String>) -> Option<u32> {
    if current != saved {
        current.map(|raw| raw.trim().parse().unwrap_or(0))
    } else {
        None
    }
}

impl SettingsDraft {
    /// 保存済みドラフト（`self`）と編集中ドラフト（`current`）の差分から、
    /// VR 側と共有する 20 項目すべての未保存パッチを生成する。
    pub(super) fn diff_shared(
        &self,
        current: &Self,
    ) -> Option<ditovr_core::vr::settings_page::SettingsPatch> {
        let mut patch = ditovr_core::vr::settings_page::SettingsPatch::default();
        if current.overlay_mode != self.overlay_mode {
            patch.overlay_mode = Some(settings::overlay_mode(current.overlay_mode));
        }
        if current.overlay_anchor != self.overlay_anchor {
            patch.overlay_anchor = Some(settings::overlay_anchor(current.overlay_anchor));
        }
        patch.overlay_x = parse_changed_number(
            self.overlay_numbers.first(),
            current.overlay_numbers.first(),
        );
        patch.overlay_y =
            parse_changed_number(self.overlay_numbers.get(1), current.overlay_numbers.get(1));
        patch.overlay_z =
            parse_changed_number(self.overlay_numbers.get(2), current.overlay_numbers.get(2));
        patch.overlay_distance_m =
            parse_changed_number(self.overlay_numbers.get(3), current.overlay_numbers.get(3));
        patch.overlay_width_m =
            parse_changed_number(self.overlay_numbers.get(4), current.overlay_numbers.get(4));
        patch.overlay_scale =
            parse_changed_number(self.overlay_numbers.get(5), current.overlay_numbers.get(5));
        patch.overlay_rotation_deg =
            parse_changed_number(self.overlay_numbers.get(6), current.overlay_numbers.get(6));
        patch.overlay_opacity =
            parse_changed_number(self.overlay_numbers.get(7), current.overlay_numbers.get(7));
        if current.sound_only != self.sound_only {
            patch.notification_sound_only = Some(current.sound_only);
        }
        if (current.volume - self.volume).abs() > 1e-4 {
            patch.notification_volume = Some(f64::from(current.volume) / 100.0);
        }
        patch.notification_timeout =
            parse_changed_number(self.numbers.first(), current.numbers.first());
        patch.max_title_length = parse_changed_usize(self.numbers.get(1), current.numbers.get(1));
        patch.max_content_length = parse_changed_usize(self.numbers.get(2), current.numbers.get(2));
        if current.recovery_enabled != self.recovery_enabled {
            patch.xsoverlay_recovery = Some(current.recovery_enabled);
        }
        if current.recovery_steamvr_only != self.recovery_steamvr_only {
            patch.xsoverlay_recovery_only_while_steamvr = Some(current.recovery_steamvr_only);
        }
        patch.xsoverlay_recovery_delay_secs =
            parse_changed_u32(self.numbers.get(3), current.numbers.get(3));
        patch.xsoverlay_recovery_max_restarts =
            parse_changed_u32(self.numbers.get(4), current.numbers.get(4));
        if current.auto_exit != self.auto_exit {
            patch.auto_exit_with_vr = Some(current.auto_exit);
        }
        (!patch.is_empty()).then_some(patch)
    }

    /// 指定した折りたたみセクション内に未保存の変更があるかを判定する。
    pub(super) fn section_dirty(
        &self,
        current: &Self,
        section: settings::CollapsibleSection,
    ) -> bool {
        match section {
            settings::CollapsibleSection::NotificationCore => {
                current.sound_only != self.sound_only
                    || current.receive != self.receive
                    || current.numbers.first() != self.numbers.first()
            }
            settings::CollapsibleSection::SoundCore => {
                current.sound != self.sound
                    || current.file != self.file
                    || (current.volume - self.volume).abs() > 1e-4
            }
            settings::CollapsibleSection::TextLimits => {
                current.numbers.get(1) != self.numbers.get(1)
                    || current.numbers.get(2) != self.numbers.get(2)
            }
            settings::CollapsibleSection::OverlayCore => {
                current.overlay_mode != self.overlay_mode
                    || current.overlay_anchor != self.overlay_anchor
            }
            settings::CollapsibleSection::OverlayDetails => {
                current.overlay_numbers != self.overlay_numbers
            }
            settings::CollapsibleSection::RecoveryStartupCore => {
                current.recovery_enabled != self.recovery_enabled
                    || current.auto_exit != self.auto_exit
            }
            settings::CollapsibleSection::RecoveryDetails => {
                current.recovery_steamvr_only != self.recovery_steamvr_only
                    || current.numbers.get(3) != self.numbers.get(3)
                    || current.numbers.get(4) != self.numbers.get(4)
            }
            settings::CollapsibleSection::AppDetails => false,
        }
    }

    /// 「接続」タブの「詳細設定」折りたたみ内に未保存の変更があるかを判定する。
    pub(super) fn connection_details_dirty(&self, current: &Self, secret_edited: bool) -> bool {
        secret_edited
            || current.client_id != self.client_id
            || current.redirect_uri != self.redirect_uri
            || current.bot_guild != self.bot_guild
            || current.bot_user != self.bot_user
            || current.demo_bot != self.demo_bot
    }
}

impl Workspace {
    fn capture_draft(&self, cx: &App) -> SettingsDraft {
        let view = self.runtime_view.as_ref();
        let inputs = self.detail_inputs.as_ref();
        let credential = |index: usize, fallback: String| {
            inputs
                .and_then(|i| i.credentials.get(index))
                .map(|i| i.read(cx).value().to_string())
                .unwrap_or(fallback)
        };
        SettingsDraft {
            sound_only: self.sound_only,
            sound: self.sound,
            file: if self.sound == Sound::File {
                self.file.clone()
            } else {
                None
            },
            volume: self.volume_value,
            dark: self.dark,
            auto_exit: self.auto_exit,
            recovery_enabled: self.recovery_enabled,
            recovery_steamvr_only: self.recovery_steamvr_only,
            demo_bot: self.demo_bot,
            overlay_mode: self.overlay_mode.read(cx).selected,
            overlay_anchor: self.overlay_anchor.read(cx).selected,
            receive: self.receive.read(cx).selected,
            client_id: inputs
                .map(|i| i.client_id.read(cx).value().to_string())
                .unwrap_or_else(|| view.map(|v| v.client_id.clone()).unwrap_or_default()),
            allowlist: self.allowlist.clone(),
            redirect_uri: credential(1, view.map(|v| v.redirect_uri.clone()).unwrap_or_default()),
            bot_guild: credential(3, view.map(|v| v.bot_guild.clone()).unwrap_or_default()),
            bot_user: credential(4, view.map(|v| v.bot_user.clone()).unwrap_or_default()),
            numbers: if self.runtime_numbers.is_empty() {
                view.map(|v| Self::runtime_number_values(v).into())
                    .unwrap_or_default()
            } else {
                self.runtime_numbers
                    .iter()
                    .map(|i| i.read(cx).value().to_string())
                    .collect()
            },
            overlay_numbers: if self.overlay_numbers.is_empty() {
                view.map(|v| Self::overlay_number_values(v).into())
                    .unwrap_or_else(|| Self::default_overlay_number_values().into())
            } else {
                self.overlay_numbers
                    .iter()
                    .map(|i| i.read(cx).value().to_string())
                    .collect()
            },
        }
    }

    pub(super) fn commit_draft(&mut self, cx: &App) {
        self.saved_draft = Some(self.capture_draft(cx));
        self.saved_shared_base = self
            .runtime_view
            .as_ref()
            .map(ditovr_core::vr::settings_page::SettingsValues::from);
        self.sync_shared_draft(cx);
    }

    /// VR 側と共有する設定項目のうち、デスクトップ側で未保存編集中の差分だけを返す。
    pub(super) fn unsaved_shared_patch(
        &self,
        cx: &App,
    ) -> Option<ditovr_core::vr::settings_page::SettingsPatch> {
        let saved = self.saved_draft.as_ref()?;
        saved.diff_shared(&self.capture_draft(cx))
    }

    pub(super) fn sync_shared_draft(&self, cx: &App) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let unsaved = if self.runtime_reload {
            None
        } else {
            self.unsaved_shared_patch(cx)
        };
        runtime.publish_desktop_draft(unsaved);
    }

    fn secret_edited(&self, cx: &App) -> bool {
        self.detail_inputs.as_ref().is_some_and(|inputs| {
            [0, 2].into_iter().any(|i| {
                inputs
                    .credentials
                    .get(i)
                    .is_some_and(|input| !input.read(cx).value().is_empty())
            })
        })
    }

    pub(super) fn is_dirty(&self, cx: &App) -> bool {
        self.secret_edited(cx)
            || self
                .saved_draft
                .as_ref()
                .is_some_and(|saved| *saved != self.capture_draft(cx))
    }

    pub(super) fn section_dirty(&self, section: settings::CollapsibleSection, cx: &App) -> bool {
        if self.runtime_reload {
            return false;
        }
        self.saved_draft
            .as_ref()
            .is_some_and(|saved| saved.section_dirty(&self.capture_draft(cx), section))
    }

    pub(super) fn connection_details_dirty(&self, cx: &App) -> bool {
        if self.runtime_reload {
            return false;
        }
        let secret_edited = self.secret_edited(cx);
        self.saved_draft.as_ref().map_or(secret_edited, |saved| {
            saved.connection_details_dirty(&self.capture_draft(cx), secret_edited)
        })
    }

    pub(super) fn is_editing_for_update(&self, cx: &App) -> bool {
        // 保存が終わった直後（フォームの再同期は次の描画）は、値が保存済みと一致している。トレイ格納中は
        // 描画されず再同期が走らないため、この間を未保存と見なすと更新が待ち続ける。
        blocks_auto_update(
            self.is_dirty(cx) && !self.runtime_reload,
            self.runtime_busy,
            self.picking,
            &self.allowlist_input.read(cx).value(),
        )
    }

    pub(super) fn discard_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(saved) = self.saved_draft.clone() else {
            return;
        };
        let now = Instant::now();
        self.sound_only = saved.sound_only;
        self.file = saved.file;
        self.set_sound(saved.sound);
        self.volume_value = saved.volume;
        self.volume_motion.set(saved.volume, now, self.reduced);
        self.mode_motion
            .set(saved.sound_only as u8 as f32, now, self.reduced);
        self.auto_exit = saved.auto_exit;
        self.recovery_enabled = saved.recovery_enabled;
        self.recovery_steamvr_only = saved.recovery_steamvr_only;
        self.demo_bot = saved.demo_bot;
        self.allowlist = saved.allowlist;
        self.clear_allowlist_input(window, cx);
        self.dark = saved.dark;
        theme::apply(self.dark, window, cx);
        self.overlay_mode.update(cx, |s, cx| {
            s.selected = saved.overlay_mode;
            s.close(cx);
        });
        self.overlay_anchor.update(cx, |s, cx| {
            s.selected = saved.overlay_anchor;
            s.close(cx);
        });
        self.receive.update(cx, |s, cx| {
            s.selected = saved.receive;
            s.close(cx);
        });
        self.source.update(cx, |s, cx| {
            s.selected = match saved.sound {
                Sound::Silent => 0,
                Sound::Chime => 1,
                Sound::File => 2,
            };
            s.close(cx);
        });
        self.sync_toggles(now);
        if let Some(inputs) = &self.detail_inputs {
            inputs
                .client_id
                .update(cx, |s, cx| s.set_value(saved.client_id, window, cx));
            // 空欄は保存済み認証情報の保持を意味する。復元のために秘密値を読み出さない。
            for (input, value) in inputs.credentials.iter().zip([
                String::new(),
                saved.redirect_uri,
                String::new(),
                saved.bot_guild,
                saved.bot_user,
            ]) {
                input.update(cx, |s, cx| s.set_value(value, window, cx));
            }
        }
        for (input, value) in self.runtime_numbers.iter().zip(saved.numbers) {
            input.update(cx, |s, cx| s.set_value(value, window, cx));
        }
        for (input, value) in self.overlay_numbers.iter().zip(saved.overlay_numbers) {
            input.update(cx, |s, cx| s.set_value(value, window, cx));
        }
        self.notice = false;
        self.error = false;
        self.sync_shared_draft(cx);
        cx.notify();
    }

    pub(super) fn watch_number_inputs(&mut self, cx: &mut Context<Self>) {
        self.number_subscriptions = self
            .runtime_numbers
            .iter()
            .map(|input| {
                cx.subscribe(input, |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                })
            })
            .collect();
    }

    pub(super) fn watch_overlay_number_inputs(&mut self, cx: &mut Context<Self>) {
        self.overlay_number_subscriptions = self
            .overlay_numbers
            .iter()
            .map(|input| {
                cx.subscribe(input, |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                })
            })
            .collect();
    }

    pub(super) fn watch_detail_inputs(&mut self, cx: &mut Context<Self>) {
        let Some(inputs) = &self.detail_inputs else {
            return;
        };
        self.detail_subscriptions = std::iter::once(&inputs.client_id)
            .chain(inputs.credentials.iter())
            .map(|input| {
                cx.subscribe(input, |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                })
            })
            .collect();
    }
}

fn blocks_auto_update(
    dirty: bool,
    runtime_busy: bool,
    picking: bool,
    allowlist_input: &str,
) -> bool {
    dirty || runtime_busy || picking || !allowlist_input.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::{SettingsDraft, Sound, Workspace, blocks_auto_update};
    use ditovr_core::config::{OverlayAnchor, OverlayMode};
    use ditovr_core::vr::settings_page::{
        ConflictKind, EditSource, SettingsPatch, SettingsValues, SharedSetting,
        resolve_save_conflicts,
    };

    fn sample_draft() -> SettingsDraft {
        SettingsDraft {
            sound_only: false,
            sound: Sound::Chime,
            file: None,
            volume: 60.0,
            dark: true,
            auto_exit: true,
            recovery_enabled: false,
            recovery_steamvr_only: true,
            demo_bot: false,
            overlay_mode: 0,
            overlay_anchor: 0,
            receive: 0,
            client_id: String::new(),
            allowlist: vec![],
            redirect_uri: String::new(),
            bot_guild: String::new(),
            bot_user: String::new(),
            numbers: vec![
                "5".into(),
                "35".into(),
                "70".into(),
                "10".into(),
                "3".into(),
            ],
            overlay_numbers: Workspace::default_overlay_number_values().into(),
        }
    }

    #[test]
    fn settings_draft_tracks_all_shared_overlay_fields() {
        let saved = sample_draft();
        assert_eq!(saved.diff_shared(&saved), None);
        let base = SettingsValues::defaults();

        for field in SharedSetting::ALL {
            let mut edited = saved.clone();
            let mut vr_patch = SettingsPatch::default();
            match field {
                SharedSetting::OverlayMode => {
                    edited.overlay_mode = 1;
                    vr_patch.overlay_mode = Some(OverlayMode::Native);
                }
                SharedSetting::OverlayAnchor => {
                    edited.overlay_anchor = 1;
                    vr_patch.overlay_anchor = Some(OverlayAnchor::Right);
                }
                SharedSetting::OverlayX => {
                    edited.overlay_numbers[0] = "0.25".into();
                    vr_patch.overlay_x = Some(-0.25);
                }
                SharedSetting::OverlayY => {
                    edited.overlay_numbers[1] = "0.30".into();
                    vr_patch.overlay_y = Some(-0.30);
                }
                SharedSetting::OverlayZ => {
                    edited.overlay_numbers[2] = "0.35".into();
                    vr_patch.overlay_z = Some(-0.35);
                }
                SharedSetting::OverlayDistance => {
                    edited.overlay_numbers[3] = "1.50".into();
                    vr_patch.overlay_distance_m = Some(2.0);
                }
                SharedSetting::OverlayWidth => {
                    edited.overlay_numbers[4] = "0.80".into();
                    vr_patch.overlay_width_m = Some(0.40);
                }
                SharedSetting::OverlayScale => {
                    edited.overlay_numbers[5] = "1.4".into();
                    vr_patch.overlay_scale = Some(0.8);
                }
                SharedSetting::OverlayRotation => {
                    edited.overlay_numbers[6] = "45".into();
                    vr_patch.overlay_rotation_deg = Some(-45.0);
                }
                SharedSetting::OverlayOpacity => {
                    edited.overlay_numbers[7] = "0.75".into();
                    vr_patch.overlay_opacity = Some(0.50);
                }
                SharedSetting::NotificationSoundOnly => {
                    edited.sound_only = true;
                    let desktop_unsaved = saved.diff_shared(&edited).unwrap();
                    assert_eq!(desktop_unsaved.notification_sound_only, Some(true));
                    let mut alt_base = base.clone();
                    alt_base.notification_sound_only = true;
                    let report = resolve_save_conflicts(
                        EditSource::Vr,
                        &alt_base,
                        &alt_base,
                        &SettingsPatch {
                            notification_sound_only: Some(false),
                            ..SettingsPatch::default()
                        },
                        Some(&desktop_unsaved),
                    );
                    assert!(report.conflicts.iter().any(|c| {
                        c.field == SharedSetting::NotificationSoundOnly
                            && c.kind == ConflictKind::UnsavedEditInOtherPath
                    }));
                    continue;
                }
                SharedSetting::NotificationVolume => {
                    edited.volume = 80.0;
                    vr_patch.notification_volume = Some(0.45);
                }
                SharedSetting::NotificationTimeout => {
                    edited.numbers[0] = "12".into();
                    vr_patch.notification_timeout = Some(15.0);
                }
                SharedSetting::MaxTitleLength => {
                    edited.numbers[1] = "50".into();
                    vr_patch.max_title_length = Some(60);
                }
                SharedSetting::MaxContentLength => {
                    edited.numbers[2] = "120".into();
                    vr_patch.max_content_length = Some(150);
                }
                SharedSetting::RecoveryEnabled => {
                    edited.recovery_enabled = true;
                    let desktop_unsaved = saved.diff_shared(&edited).unwrap();
                    assert_eq!(desktop_unsaved.xsoverlay_recovery, Some(true));
                    let mut alt_base = base.clone();
                    alt_base.xsoverlay_recovery = true;
                    let report = resolve_save_conflicts(
                        EditSource::Vr,
                        &alt_base,
                        &alt_base,
                        &SettingsPatch {
                            xsoverlay_recovery: Some(false),
                            ..SettingsPatch::default()
                        },
                        Some(&desktop_unsaved),
                    );
                    assert!(report.conflicts.iter().any(|c| {
                        c.field == SharedSetting::RecoveryEnabled
                            && c.kind == ConflictKind::UnsavedEditInOtherPath
                    }));
                    continue;
                }
                SharedSetting::RecoveryOnlyWhileSteamVr => {
                    edited.recovery_steamvr_only = false;
                    let desktop_unsaved = saved.diff_shared(&edited).unwrap();
                    assert_eq!(
                        desktop_unsaved.xsoverlay_recovery_only_while_steamvr,
                        Some(false)
                    );
                    let mut alt_base = base.clone();
                    alt_base.xsoverlay_recovery_only_while_steamvr = false;
                    let report = resolve_save_conflicts(
                        EditSource::Vr,
                        &alt_base,
                        &alt_base,
                        &SettingsPatch {
                            xsoverlay_recovery_only_while_steamvr: Some(true),
                            ..SettingsPatch::default()
                        },
                        Some(&desktop_unsaved),
                    );
                    assert!(report.conflicts.iter().any(|c| {
                        c.field == SharedSetting::RecoveryOnlyWhileSteamVr
                            && c.kind == ConflictKind::UnsavedEditInOtherPath
                    }));
                    continue;
                }
                SharedSetting::RecoveryDelaySecs => {
                    edited.numbers[3] = "25".into();
                    vr_patch.xsoverlay_recovery_delay_secs = Some(30);
                }
                SharedSetting::RecoveryMaxRestarts => {
                    edited.numbers[4] = "5".into();
                    vr_patch.xsoverlay_recovery_max_restarts = Some(7);
                }
                SharedSetting::AutoExitWithVr => {
                    edited.auto_exit = false;
                    let desktop_unsaved = saved.diff_shared(&edited).unwrap();
                    assert_eq!(desktop_unsaved.auto_exit_with_vr, Some(false));
                    let mut alt_base = base.clone();
                    alt_base.auto_exit_with_vr = false;
                    let report = resolve_save_conflicts(
                        EditSource::Vr,
                        &alt_base,
                        &alt_base,
                        &SettingsPatch {
                            auto_exit_with_vr: Some(true),
                            ..SettingsPatch::default()
                        },
                        Some(&desktop_unsaved),
                    );
                    assert!(report.conflicts.iter().any(|c| {
                        c.field == SharedSetting::AutoExitWithVr
                            && c.kind == ConflictKind::UnsavedEditInOtherPath
                    }));
                    continue;
                }
            }
            let desktop_unsaved = saved
                .diff_shared(&edited)
                .unwrap_or_else(|| panic!("draft did not detect edit on {field:?}"));
            let report = resolve_save_conflicts(
                EditSource::Vr,
                &base,
                &base,
                &vr_patch,
                Some(&desktop_unsaved),
            );
            assert!(
                report.conflicts.iter().any(|c| {
                    c.field == field && c.kind == ConflictKind::UnsavedEditInOtherPath
                }),
                "conflict detection missed unsaved desktop edit for {field:?}: {:?}",
                report.conflicts
            );
        }

        // Invalid partial numeric input on a placement field must still surface as an unsaved conflict.
        let mut invalid = saved.clone();
        invalid.overlay_numbers[3] = "abc".into();
        let patch = saved.diff_shared(&invalid).unwrap();
        assert!(patch.overlay_distance_m.is_some_and(f64::is_nan));
        let report = resolve_save_conflicts(
            EditSource::Vr,
            &base,
            &base,
            &SettingsPatch {
                overlay_distance_m: Some(1.5),
                ..SettingsPatch::default()
            },
            Some(&patch),
        );
        assert!(report.conflicts.iter().any(|c| {
            c.field == SharedSetting::OverlayDistance
                && c.kind == ConflictKind::UnsavedEditInOtherPath
        }));
    }

    #[test]
    fn section_dirty_and_connection_details_dirty_scope_unsaved_edits_to_each_section() {
        use crate::settings::{CollapsibleSection, CollapsibleState};

        let base = SettingsDraft {
            sound_only: false,
            sound: Sound::Chime,
            file: None,
            volume: 60.0,
            dark: true,
            auto_exit: true,
            recovery_enabled: false,
            recovery_steamvr_only: true,
            demo_bot: false,
            overlay_mode: 0,
            overlay_anchor: 0,
            receive: 0,
            client_id: "123".into(),
            allowlist: vec![],
            redirect_uri: "http://127.0.0.1:8080".into(),
            bot_guild: String::new(),
            bot_user: String::new(),
            numbers: vec![
                "5".into(),
                "40".into(),
                "200".into(),
                "15".into(),
                "3".into(),
            ],
            overlay_numbers: vec![
                "0".into(),
                "0".into(),
                "0".into(),
                "0.8".into(),
                "0.4".into(),
                "1".into(),
                "0".into(),
                "0.95".into(),
            ],
        };
        let state = CollapsibleState::default();
        for section in CollapsibleSection::ALL {
            assert!(!base.section_dirty(&base, section));
            assert!(!state.shows_dirty_badge(section, base.section_dirty(&base, section)));
        }
        assert!(!base.connection_details_dirty(&base, false));

        // 既定で閉じている 3 つの設定詳細セクションが個別に「変更あり」を検知する。
        let mut text_edit = base.clone();
        text_edit.numbers[1] = "64".into();
        assert!(base.section_dirty(&text_edit, CollapsibleSection::TextLimits));
        assert!(state.shows_dirty_badge(
            CollapsibleSection::TextLimits,
            base.section_dirty(&text_edit, CollapsibleSection::TextLimits)
        ));
        assert!(!base.section_dirty(&text_edit, CollapsibleSection::NotificationCore));

        let mut overlay_detail_edit = base.clone();
        overlay_detail_edit.overlay_numbers[3] = "1.2".into();
        assert!(base.section_dirty(&overlay_detail_edit, CollapsibleSection::OverlayDetails));
        assert!(state.shows_dirty_badge(
            CollapsibleSection::OverlayDetails,
            base.section_dirty(&overlay_detail_edit, CollapsibleSection::OverlayDetails)
        ));
        assert!(!base.section_dirty(&overlay_detail_edit, CollapsibleSection::OverlayCore));

        let mut recovery_detail_edit = base.clone();
        recovery_detail_edit.numbers[4] = "6".into();
        assert!(base.section_dirty(&recovery_detail_edit, CollapsibleSection::RecoveryDetails));
        assert!(state.shows_dirty_badge(
            CollapsibleSection::RecoveryDetails,
            base.section_dirty(&recovery_detail_edit, CollapsibleSection::RecoveryDetails)
        ));
        assert!(!base.section_dirty(
            &recovery_detail_edit,
            CollapsibleSection::RecoveryStartupCore
        ));

        // 「接続」タブの「詳細設定」も入力または Secret 編集で変更ありになる。
        let mut conn_edit = base.clone();
        conn_edit.client_id = "999".into();
        assert!(base.connection_details_dirty(&conn_edit, false));
        assert!(base.connection_details_dirty(&base, true));
    }

    #[test]
    fn busy_operations_and_unsubmitted_edits_each_hold_back_auto_update() {
        assert!(blocks_auto_update(true, false, false, ""));
        assert!(blocks_auto_update(false, true, false, ""));
        assert!(blocks_auto_update(false, false, true, ""));
        assert!(blocks_auto_update(false, false, false, " 123 "));
        assert!(!blocks_auto_update(false, false, false, " \t"));
    }
}

//! GPUIと共通Coreの境界。ブロックする処理はワーカーで実行し、UIにはViewだけを返す。
use super::*;
use crate::runtime::{Patch, Runtime, Theme, View};
use std::time::Duration;

// 作成時のプレースホルダーと表示ラベルを Core スキーマから参照する。
const CREDENTIAL_KEYS: [ditovr_core::config::schema::SettingKey; 5] = [
    ditovr_core::config::schema::SettingKey::ClientSecret,
    ditovr_core::config::schema::SettingKey::RedirectUri,
    ditovr_core::config::schema::SettingKey::BotToken,
    ditovr_core::config::schema::SettingKey::BotGuildId,
    ditovr_core::config::schema::SettingKey::BotUserId,
];

fn credential_field_label(
    key: ditovr_core::config::schema::SettingKey,
) -> (String, &'static str, bool) {
    let spec = ditovr_core::config::schema::spec(key);
    let masked = matches!(spec.kind, ditovr_core::config::schema::ValueKind::Secret);
    let label = if masked {
        format!("{}（空欄なら保持）", spec.label)
    } else {
        spec.label.to_owned()
    };
    (label, spec.description, masked)
}

impl Workspace {
    pub(super) fn runtime_number_values(view: &View) -> [String; 5] {
        use ditovr_core::config::schema::SettingKey;
        [
            SettingKey::NotificationTimeout
                .number_spec()
                .format_input(view.timeout),
            view.max_title.to_string(),
            view.max_content.to_string(),
            view.recovery_policy.restart_delay.as_secs().to_string(),
            view.recovery_policy.max_restarts.to_string(),
        ]
    }

    pub(super) fn overlay_number_values(view: &View) -> [String; 8] {
        use ditovr_core::config::schema::SettingKey;
        [
            SettingKey::OverlayX
                .number_spec()
                .format_input(view.overlay_x),
            SettingKey::OverlayY
                .number_spec()
                .format_input(view.overlay_y),
            SettingKey::OverlayZ
                .number_spec()
                .format_input(view.overlay_z),
            SettingKey::OverlayDistanceM
                .number_spec()
                .format_input(view.overlay_distance_m),
            SettingKey::OverlayWidthM
                .number_spec()
                .format_input(view.overlay_width_m),
            SettingKey::OverlayScale
                .number_spec()
                .format_input(view.overlay_scale),
            SettingKey::OverlayRotationDeg
                .number_spec()
                .format_input(view.overlay_rotation_deg),
            SettingKey::OverlayOpacity
                .number_spec()
                .format_input(view.overlay_opacity),
        ]
    }

    pub(super) fn default_overlay_number_values() -> [String; 8] {
        ditovr_core::config::schema::SettingKey::OVERLAY_PLACEMENT_NUMBERS
            .map(|key| key.number_spec().format_input(key.default_f64()))
    }

    pub(super) fn ensure_overlay_numbers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.overlay_numbers.is_empty() {
            return;
        }
        let values = self
            .runtime_view
            .as_ref()
            .map(Self::overlay_number_values)
            .unwrap_or_else(Self::default_overlay_number_values);
        self.overlay_numbers = values
            .into_iter()
            .map(|value| cx.new(|cx| InputState::new(window, cx).default_value(value)))
            .collect();
        self.watch_overlay_number_inputs(cx);
    }

    pub(super) fn step_overlay_number(
        &mut self,
        index: usize,
        delta_steps: i32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use ditovr_core::config::schema::SettingKey;
        let Some(&key) = SettingKey::OVERLAY_PLACEMENT_NUMBERS.get(index) else {
            return;
        };
        let Some(input) = self.overlay_numbers.get(index).cloned() else {
            return;
        };
        let spec = key.number_spec();
        let fallback = self
            .runtime_view
            .as_ref()
            .map(|v| match key {
                SettingKey::OverlayX => v.overlay_x,
                SettingKey::OverlayY => v.overlay_y,
                SettingKey::OverlayZ => v.overlay_z,
                SettingKey::OverlayDistanceM => v.overlay_distance_m,
                SettingKey::OverlayWidthM => v.overlay_width_m,
                SettingKey::OverlayScale => v.overlay_scale,
                SettingKey::OverlayRotationDeg => v.overlay_rotation_deg,
                SettingKey::OverlayOpacity => v.overlay_opacity,
                _ => key.default_f64(),
            })
            .unwrap_or_else(|| key.default_f64());
        let current = input
            .read(cx)
            .value()
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(fallback);
        let next = spec.step_clamped(current, delta_steps);
        let formatted = spec.format_input(next);
        input.update(cx, |s, cx| s.set_value(formatted, window, cx));
        cx.notify();
    }

    pub(super) fn step_runtime_number(
        &mut self,
        index: usize,
        delta_steps: i32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use ditovr_core::config::schema::SettingKey;
        const KEYS: [SettingKey; 5] = [
            SettingKey::NotificationTimeout,
            SettingKey::MaxTitleLength,
            SettingKey::MaxContentLength,
            SettingKey::XsOverlayRecoveryDelaySecs,
            SettingKey::XsOverlayRecoveryMaxRestarts,
        ];
        let Some(&key) = KEYS.get(index) else {
            return;
        };
        let Some(input) = self.runtime_numbers.get(index).cloned() else {
            return;
        };
        let spec = key.number_spec();
        let fallback = self
            .runtime_view
            .as_ref()
            .map(|v| match key {
                SettingKey::NotificationTimeout => v.timeout,
                SettingKey::MaxTitleLength => v.max_title as f64,
                SettingKey::MaxContentLength => v.max_content as f64,
                SettingKey::XsOverlayRecoveryDelaySecs => {
                    v.recovery_policy.restart_delay.as_secs() as f64
                }
                SettingKey::XsOverlayRecoveryMaxRestarts => v.recovery_policy.max_restarts as f64,
                _ => key.default_f64(),
            })
            .unwrap_or_else(|| key.default_f64());
        let current = input
            .read(cx)
            .value()
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(fallback);
        let next = spec.step_clamped(current, delta_steps);
        let formatted = spec.format_input(next);
        input.update(cx, |s, cx| s.set_value(formatted, window, cx));
        cx.notify();
    }

    /// 接続状態の取得では編集中の設定を上書きしない。
    pub(super) fn update_runtime_status(&mut self, view: &View) {
        self.discord = view.discord == 2;
        self.overlay = view.overlay_status.ready;
        self.paused = !view.running;
        self.tests = view.tests as usize;
        self.runtime_view = Some(view.clone());
    }

    pub(super) fn ensure_runtime_numbers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.runtime_numbers.is_empty() {
            return;
        }
        let Some(view) = self.runtime_view.as_ref() else {
            return;
        };
        self.runtime_numbers = Self::runtime_number_values(view)
            .into_iter()
            .map(|value| cx.new(|cx| InputState::new(window, cx).default_value(value)))
            .collect();
        self.watch_number_inputs(cx);
    }
    pub(super) fn init_runtime(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let options = crate::runtime::OPTIONS.get().cloned().unwrap_or_default();
        self.dev_mode = options.dev;
        self.overlay_trace = options.overlay_trace;
        match Runtime::new(&options) {
            Ok(runtime) => {
                // 自動接続は音声変換などで状態ロックを長く保持する。先に初期表示用の状態を読み、
                // 起動直後の画面（UIスレッド）がその完了を待たないようにする。
                let v = runtime.view();
                if !options.setup {
                    let starter = runtime.clone();
                    std::thread::spawn(move || starter.autostart());
                }
                self.apply_runtime(&v, window, cx);
                if v.error {
                    self.feedback(v.message.clone(), true, cx);
                } else {
                    self.message = v.message.clone();
                    self.error = false;
                }
                runtime.attach_update_gate(self.update_gate.clone());
                self.runtime = Some(runtime.clone());
                let shutdown_runtime = runtime.clone();
                App::on_app_quit(cx, move |_| {
                    let shutdown = shutdown_runtime.start_shutdown();
                    // Let GPUI apply its quit deadline while the runtime stops.
                    async move {
                        let _ = shutdown.await;
                    }
                })
                .detach();
                self.init_runtime_tray(window, cx);
                self.init_updater(&runtime, cx);
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                let handle = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
                    Ok(RawWindowHandle::Win32(h)) => h.hwnd.get() as usize,
                    _ => 0,
                };
                if handle != 0 {
                    crate::shell::tag_window(handle, options.preview);
                }
                cx.spawn(async move |weak, cx| {
                    loop {
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                        // 非表示（トレイ格納中）は描画されない。更新の確定要求には、表示の有無にかかわらず
                        // UIスレッドが最新の編集状態で応答する（応答しないと更新が受信の停止と再開を繰り返す）。
                        let committed = weak.update(cx, |this, cx| {
                            let editing = this.is_editing_for_update(cx);
                            let committed = this.update_gate.publish_editing(editing);
                            if committed {
                                this.feedback("更新を適用して再起動します…", false, cx);
                            }
                            committed
                        });
                        match committed {
                            Err(_) => break,
                            Ok(true) => continue,
                            Ok(false) => {}
                        }
                        if handle != 0 && !crate::shell::is_visible(handle) {
                            if runtime_exit(&weak, cx) {
                                break;
                            }
                            continue;
                        }
                        let runtime = runtime.clone();
                        let view = cx
                            .background_executor()
                            .spawn(async move { runtime.view() })
                            .await;
                        let result = weak.update(cx, |this, cx| {
                            let update_changed = this.refresh_update_status(cx);
                            if this.runtime_view.as_ref() != Some(&view) {
                                let revision_changed =
                                    this.runtime_view.as_ref().is_some_and(|prev| {
                                        prev.settings_revision != view.settings_revision
                                    });
                                this.update_runtime_status(&view);
                                if revision_changed && !this.is_dirty(cx) && !this.runtime_busy {
                                    this.runtime_reload = true;
                                }
                                cx.notify();
                            } else if update_changed {
                                cx.notify();
                            }
                        });
                        if result.is_err() {
                            break;
                        }
                        if runtime_exit(&weak, cx) {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(message) => self.feedback(message, true, cx),
        }
    }
    /// 初期読み込みと保存・取込の成功時だけ、フォーム全体と表示状態を更新する。
    pub(super) fn apply_runtime(&mut self, v: &View, window: &mut Window, cx: &mut Context<Self>) {
        self.update_runtime_status(v);
        self.auto_exit = v.auto_exit;
        self.recovery_enabled = v.recovery_policy.enabled;
        self.recovery_steamvr_only = v.recovery_policy.only_while_steamvr;
        self.dark = v.theme != Theme::Light;
        self.sync_toggles(Instant::now());
        self.volume_value = v.volume as f32;
        self.volume_motion.snap(v.volume as f32, Instant::now());
        self.volume
            .update(cx, |s, cx| s.set_value(v.volume as f32, window, cx));
        theme::apply(self.dark, window, cx);
        self.sound_only = v.sound_only;
        self.mode_motion = Spring::selection(v.sound_only as u8 as f32);
        self.set_sound(if v.sound.is_empty() {
            Sound::Silent
        } else if v.sound == "default" {
            Sound::Chime
        } else {
            Sound::File
        });
        self.file = if !v.sound.is_empty() && v.sound != "default" {
            Some(PathBuf::from(&v.sound))
        } else {
            None
        };
        self.overlay_mode.update(cx, |s, cx| {
            s.selected = settings::overlay_index(v.overlay_mode);
            cx.notify();
        });
        self.overlay_anchor.update(cx, |s, cx| {
            s.selected = settings::overlay_anchor_index(v.overlay_anchor);
            cx.notify();
        });
        self.receive.update(cx, |s, cx| {
            s.selected = ditovr_core::config::schema::receive_mode_index(v.receive);
            cx.notify();
        });
        self.source.update(cx, |s, cx| {
            s.selected = match self.sound {
                Sound::Silent => 0,
                Sound::Chime => 1,
                Sound::File => 2,
            };
            cx.notify();
        });
        self.allowlist = v
            .allowlist
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        self.clear_allowlist_input(window, cx);
        if let Some(inputs) = self.detail_inputs.as_ref() {
            inputs
                .client_id
                .update(cx, |s, cx| s.set_value(v.client_id.clone(), window, cx));
            for (i, value) in [
                String::new(),
                v.redirect_uri.clone(),
                String::new(),
                v.bot_guild.clone(),
                v.bot_user.clone(),
            ]
            .into_iter()
            .enumerate()
            {
                if let Some(input) = inputs.credentials.get(i) {
                    input.update(cx, |s, cx| s.set_value(value, window, cx));
                }
            }
        }
        if self.runtime_numbers.is_empty() {
            self.ensure_runtime_numbers(window, cx);
        } else {
            for (input, value) in self
                .runtime_numbers
                .iter()
                .zip(Self::runtime_number_values(v))
            {
                input.update(cx, |s, cx| s.set_value(value, window, cx));
            }
        }
        if self.overlay_numbers.is_empty() {
            self.ensure_overlay_numbers(window, cx);
        } else {
            for (input, value) in self
                .overlay_numbers
                .iter()
                .zip(Self::overlay_number_values(v))
            {
                input.update(cx, |s, cx| s.set_value(value, window, cx));
            }
        }
    }
    pub(super) fn init_runtime_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.runtime_view.clone() else {
            return;
        };
        if let Some(inputs) = self.detail_inputs.as_mut() {
            inputs
                .client_id
                .update(cx, |s, cx| s.set_value(view.client_id.clone(), window, cx));
            inputs.credentials = CREDENTIAL_KEYS
                .into_iter()
                .map(|key| {
                    let (label, _, masked) = credential_field_label(key);
                    cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder(label)
                            .masked(masked)
                    })
                })
                .collect();
            for (i, value) in [
                (1, view.redirect_uri),
                (3, view.bot_guild),
                (4, view.bot_user),
            ] {
                inputs.credentials[i].update(cx, |s, cx| s.set_value(value, window, cx));
            }
        }
    }
    pub(super) fn runtime_credential_fields(&self) -> Vec<AnyElement> {
        let Some(inputs) = self.detail_inputs.as_ref() else {
            return vec![];
        };
        CREDENTIAL_KEYS
            .into_iter()
            .zip(&inputs.credentials)
            .map(|(key, input)| {
                let (name, description, _) = credential_field_label(key);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(div().w_full().min_w_0().child(name))
                    .child(div().w_full().min_w_0().child(self.note(description)))
                    .child(
                        Input::new(input)
                            .w_full()
                            .min_h(px(40.))
                            .disabled(!self.details),
                    )
                    .into_any_element()
            })
            .collect()
    }
    fn runtime_patch(&self, cx: &App) -> Patch {
        let mut patch = Patch {
            overlay_mode: Some(settings::overlay_mode(self.overlay_mode.read(cx).selected)),
            overlay_anchor: Some(settings::overlay_anchor(
                self.overlay_anchor.read(cx).selected,
            )),
            volume: Some(self.volume_value as f64),
            sound_only: Some(self.sound_only),
            sound: Some(match self.sound {
                Sound::Silent => String::new(),
                Sound::Chime => "default".into(),
                Sound::File => self
                    .file
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            }),
            theme: Some(if self.dark { Theme::Dark } else { Theme::Light }),
            auto_exit: Some(self.auto_exit),
            xsoverlay_recovery: Some(self.recovery_enabled),
            xsoverlay_recovery_only_while_steamvr: Some(self.recovery_steamvr_only),
            allowlist: Some(self.allowlist.join(", ")),
            receive: Some(ditovr_core::config::schema::receive_mode_from_index(
                self.receive.read(cx).selected,
            )),
            ..Patch::default()
        };
        if let Some(inputs) = &self.detail_inputs {
            patch.client_id = Some(inputs.client_id.read(cx).value().to_string());
            // 認証情報は入力から直接Patchへ渡し、表示用Viewや複製した配列へ入れない。
            if let [secret, redirect_uri, bot_token, bot_guild, bot_user] =
                inputs.credentials.as_slice()
            {
                patch.secret = Some(secret.read(cx).value().to_string());
                patch.redirect_uri = Some(redirect_uri.read(cx).value().to_string());
                patch.bot_token = Some(bot_token.read(cx).value().to_string());
                patch.bot_guild = Some(bot_guild.read(cx).value().to_string());
                patch.bot_user = Some(bot_user.read(cx).value().to_string());
            }
        }
        if let [timeout, max_title, max_content, ..] = self.runtime_numbers.as_slice() {
            patch.timeout = Some(timeout.read(cx).value().trim().parse().unwrap_or(f64::NAN));
            patch.max_title = Some(max_title.read(cx).value().trim().parse().unwrap_or(0));
            patch.max_content = Some(max_content.read(cx).value().trim().parse().unwrap_or(0));
        }
        if let [x, y, z, distance, width, scale, rotation, opacity] =
            self.overlay_numbers.as_slice()
        {
            let parse = |input: &Entity<InputState>| {
                input.read(cx).value().trim().parse().unwrap_or(f64::NAN)
            };
            patch.overlay_x = Some(parse(x));
            patch.overlay_y = Some(parse(y));
            patch.overlay_z = Some(parse(z));
            patch.overlay_distance_m = Some(parse(distance));
            patch.overlay_width_m = Some(parse(width));
            patch.overlay_scale = Some(parse(scale));
            patch.overlay_rotation_deg = Some(parse(rotation));
            patch.overlay_opacity = Some(parse(opacity));
        }
        patch
    }
    pub(super) fn runtime_action(&mut self, action: &'static str, cx: &mut Context<Self>) {
        let Some(runtime) = self.runtime.clone() else {
            return;
        };
        if self.runtime_busy || self.update_gate.is_committed() {
            return;
        }
        let patch = if action == "save" {
            match self.recovery_limits(cx) {
                Ok((delay, max_restarts)) => Patch {
                    xsoverlay_recovery_delay_secs: Some(delay),
                    xsoverlay_recovery_max_restarts: Some(max_restarts),
                    edit_source: Some(ditovr_core::vr::settings_page::EditSource::Desktop),
                    base_values: self.saved_shared_base.clone(),
                    ..self.runtime_patch(cx)
                },
                Err(message) => {
                    self.feedback(message, true, cx);
                    return;
                }
            }
        } else if action == "audition" {
            self.runtime_patch(cx)
        } else {
            Patch::default()
        };
        let exhausted_restart = action == "restart_xsoverlay"
            && self.runtime_view.as_ref().is_some_and(|v| {
                v.recovery_status.state == ditovr_core::vr::supervisor::RecoveryState::Exhausted
            });
        self.runtime_busy = true;
        self.runtime_saving = action == "save";
        self.feedback("処理中…", false, cx);
        cx.spawn(async move |weak, cx| {
            let worker = runtime.clone();
            let (result, failed_view) = cx
                .background_executor()
                .spawn(async move {
                    let result = worker.execute(action, patch);
                    let failed_view = result.is_err().then(|| worker.view());
                    (result, failed_view)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.runtime_busy = false;
                this.runtime_saving = false;
                if let Ok(view) = &result {
                    this.update_runtime_status(view);
                } else if let Some(view) = &failed_view {
                    this.update_runtime_status(view);
                }
                if action == "save" && result.is_ok() {
                    this.runtime_reload = true;
                    this.runtime_numbers.clear();
                    this.number_subscriptions.clear();
                    this.overlay_numbers.clear();
                    this.overlay_number_subscriptions.clear();
                    // 詳細フォームは次回開いたとき、保存結果から再構築する。
                    this.detail_inputs = None;
                    this.detail_subscriptions.clear();
                    this.details = false;
                    this.detail_motion.finish();
                    // 次の描画でapply_runtimeがフォームと保存基準をまとめて更新する。
                }
                match result {
                    Ok(v) => {
                        // 描画側で文言の前方一致を使わず、保存結果の種類で案内を選ぶ。
                        let message = if action == "save" && v.preview {
                            "変更を反映しました（この起動中のみ）。".to_owned()
                        } else if exhausted_restart {
                            "自動復旧は上限に達しています。XSOverlay の手動起動を要求しました。"
                                .to_owned()
                        } else {
                            v.message
                        };
                        if action == "diagnose" {
                            this.last_diagnose_result = Some(message.clone());
                        }
                        // 保存は完了したが再接続に失敗した場合は、保存済みとして再同期しつつ失敗を赤で知らせる。
                        this.feedback(message, v.error, cx);
                    }
                    Err(e) => {
                        let text = settings_error(e);
                        if action == "diagnose" {
                            this.last_diagnose_result = Some(text.clone());
                        }
                        this.feedback(text, true, cx);
                    }
                }
            });
        })
        .detach();
    }
    pub(super) fn runtime_connection_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .gap_3()
            .py_4()
            .child(
                Button::new("connect-runtime")
                    .primary()
                    .label(if self.paused {
                        "接続を開始"
                    } else {
                        "接続を停止"
                    })
                    .disabled(self.runtime_busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.runtime_action(if this.paused { "connect" } else { "pause" }, cx)
                    })),
            )
            .into_any_element()
    }
    pub(super) fn quit_button(&self, cx: &mut Context<Self>) -> AnyElement {
        Button::new("quit-runtime")
            .label(crate::settings::BEHAVIOR_QUIT_LABEL)
            .disabled(self.update_gate.is_committed())
            .on_click(cx.listener(|this, _, _, cx| {
                if !this.update_gate.is_committed() {
                    cx.quit();
                }
            }))
            .into_any_element()
    }

    pub(super) fn dev_receive_test_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let test_count = self
            .runtime_view
            .as_ref()
            .map_or(self.tests as u64, |v| v.tests);
        let summary = match &self.last_diagnose_result {
            Some(result) => format!(
                "模擬通知を共通 Core の受信処理へ流し、送信直前で検証します（通知タブの「通知を試す」とは異なり VR には送りません）。
結果（累計 {test_count} 回）: {result}"
            ),
            None => format!(
                "模擬通知を共通 Core の受信処理へ流し、送信直前で検証します（通知タブの「通知を試す」とは異なり VR には送りません）。テスト検証: {test_count} 回"
            ),
        };
        self.row(
            crate::settings::DiagnosticsItem::DevReceiveTest.label(),
            &summary,
            Button::new("diagnose-runtime")
                .label(crate::settings::DiagnosticsItem::DevReceiveTest.label())
                .disabled(self.runtime_busy)
                .on_click(cx.listener(|this, _, _, cx| this.runtime_action("diagnose", cx))),
        )
    }
    fn init_runtime_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get() as usize,
            _ => return,
        };
        let (tx, rx) = async_channel::unbounded();
        let tray = crate::shell::tray("DiToVR", move |event| {
            let _ = tx.try_send(event);
        });
        let has_tray = tray.is_ok();
        let gate = self.update_gate.clone();
        window.on_window_should_close(cx, move |_, _| {
            if gate.is_committed() {
                return false;
            }
            if !has_tray {
                return true;
            }
            crate::shell::set_visible(handle, false);
            false
        });
        let Ok(tray) = tray else {
            return;
        };
        *self.runtime_tray.lock().unwrap_or_else(|e| e.into_inner()) = Some(tray);
        cx.spawn(async move |weak, cx| {
            loop {
                let event = rx.recv().await;
                let Ok(event) = event else {
                    break;
                };
                if weak
                    .update(cx, |this, cx| {
                        if this.update_gate.is_committed() {
                            return;
                        }
                        match event {
                            crate::shell::ShellEvent::Show => {
                                crate::shell::set_visible(handle, true)
                            }
                            crate::shell::ShellEvent::Quit => cx.quit(),
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }
}
// Coreの設定キーを画面の項目名へ置き換える。エラーの理由や範囲はそのまま残す。
fn settings_error(mut message: String) -> String {
    use ditovr_core::config::schema;
    let mut specs: Vec<_> = schema::SettingKey::ALL
        .into_iter()
        .map(schema::spec)
        .collect();
    specs.sort_by_key(|spec| std::cmp::Reverse(spec.json_key.len()));
    for spec in specs {
        message = message.replace(spec.json_key, spec.label);
    }
    message
}

fn runtime_exit(weak: &WeakEntity<Workspace>, cx: &mut AsyncApp) -> bool {
    weak.update(cx, |this, cx| {
        if this
            .runtime
            .as_ref()
            .is_some_and(|r| r.exit.load(std::sync::atomic::Ordering::Relaxed))
        {
            cx.quit();
            true
        } else {
            false
        }
    })
    .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::{CREDENTIAL_KEYS, credential_field_label, settings_error};
    use ditovr_core::config::schema::SettingKey;

    #[test]
    fn credential_field_label_masks_secrets_and_appends_the_blank_keeps_hint() {
        let (label, description, masked) = credential_field_label(SettingKey::ClientSecret);
        assert!(masked);
        assert_eq!(label, "Client Secret（空欄なら保持）");
        assert!(!description.is_empty());

        let (label, _, masked) = credential_field_label(SettingKey::RedirectUri);
        assert!(!masked);
        assert_eq!(label, SettingKey::RedirectUri.spec().label);
    }

    #[test]
    fn credential_keys_cover_exactly_the_runtime_credential_fields() {
        assert_eq!(
            CREDENTIAL_KEYS,
            [
                SettingKey::ClientSecret,
                SettingKey::RedirectUri,
                SettingKey::BotToken,
                SettingKey::BotGuildId,
                SettingKey::BotUserId,
            ]
        );
    }

    #[test]
    fn settings_error_replaces_every_json_key_with_its_screen_label() {
        let message = settings_error("REDIRECT_URI must be http or https; BOT_TOKEN is required. OVERLAY_WIDTH_M out of range".to_owned());
        assert_eq!(
            message,
            "Redirect URI must be http or https; Bot Token is required. 幅 out of range"
        );
    }

    #[test]
    fn settings_error_leaves_unrelated_text_unchanged() {
        let message = settings_error("接続に失敗しました。".to_owned());
        assert_eq!(message, "接続に失敗しました。");
    }

    #[test]
    fn settings_error_handles_recovery_key_prefixes() {
        for key in [
            SettingKey::XsOverlayRecoveryDelaySecs,
            SettingKey::XsOverlayRecoveryMaxRestarts,
            SettingKey::XsOverlayRecovery,
        ] {
            let spec = key.spec();
            assert_eq!(
                settings_error(format!("{} は範囲外です。", spec.json_key)),
                format!("{} は範囲外です。", spec.label)
            );
        }
    }
}

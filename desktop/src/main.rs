#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! GPUIホストの起動・画面状態・描画ループ。
//! connectionsは接続フォーム、settingsはスイッチ、draftは保存前の編集管理、
//! serviceは共通Coreとの非同期連携を担当する。

mod allowlist;
mod audio;
mod connections;
mod controls;
mod draft;
mod motion;
mod paths;
mod recovery;
mod refinement;
mod runtime;
mod service;
mod settings;
mod shell;
mod theme;
mod update;
mod update_view;

use audio::Sound;
use controls::{Button, Choice, ChoiceEvent, MotionSettings, Select};
use draft::SettingsDraft;
use gpui::{prelude::*, *};
use gpui_component::{
    Icon, IconName, Root, Sizable, TitleBar, h_flex,
    input::{Input, InputEvent, InputState},
    scroll::{Scrollbar, ScrollbarShow},
    slider::{Slider, SliderEvent, SliderState},
    v_flex,
};
use motion::{Fade, Panel, Spring};
use settings::Toggle;
use std::{cell::Cell, path::PathBuf, rc::Rc, time::Instant};
use theme::Palette;

const PAGE_NOTIFICATION: usize = 0;
const PAGE_OVERLAY: usize = 1;
const PAGE_CONNECTIONS: usize = 2;
const PAGE_BEHAVIOR: usize = 3;
const PAGE_DIAGNOSTICS: usize = 4;

const PAGES: [&str; 5] = ["通知", "オーバーレイ", "接続", "動作設定", "診断"];
const PAGE_WIDTHS: [f32; 5] = [58., 108., 58., 84., 58.];

const GPUI_VERSION: &str = "0.2.2";
const GPUI_COMPONENT_VERSION: &str = "0.5.1";

const HELP_TEXT: &str = "DiToVR\n\
--setup: 設定を開く（自動接続しない）\n\
--sound-only / --normal: 通知音のみ / 通常表示を指定\n\
-debug / --debug: XSOverlay を使わない Discord 受信診断（通常起動と排他）\n\
--ui-preview: ダミー表示（実設定・外部接続なし）\n\
--dev: 開発・診断用の表示と VR オーバーレイの診断トレースを有効化（環境変数 DITOVR_DEV=1 でも同じ）\n\
\n\
環境変数:\n\
DITOVR_DEV=1: --dev と同じ（診断タブに開発用の表示を出し、VR オーバーレイの診断トレースを stderr へ出力）\n\
DITOVR_OVERLAY_TRACE=1: VR オーバーレイの診断トレースのみ stderr へ出力（診断タブの開発用表示は出さない）";

fn build_kind_label() -> &'static str {
    match (cfg!(feature = "microsoft-store"), cfg!(debug_assertions)) {
        (true, true) => "Store / debug",
        (true, false) => "Store / release",
        (false, true) => "通常版 / debug",
        (false, false) => "通常版 / release",
    }
}

fn startup_version_line() -> String {
    format!(
        "DiToVR v{} ({}) / GPUI {} / gpui-component {}",
        env!("CARGO_PKG_VERSION"),
        build_kind_label(),
        GPUI_VERSION,
        GPUI_COMPONENT_VERSION,
    )
}

type UpdateKey = (
    crate::update::Phase,
    u64,
    bool,
    Option<String>,
    Option<String>,
);

struct DetailInputs {
    client_id: Entity<InputState>,
    credentials: Vec<Entity<InputState>>,
}

struct Workspace {
    // Coreの状態とUIの編集中データを分け、状態の定期取得で入力を消さない。
    runtime: Option<crate::runtime::Runtime>,
    runtime_view: Option<crate::runtime::View>,
    runtime_busy: bool,
    runtime_saving: bool,
    runtime_reload: bool,
    dev_mode: bool,
    overlay_trace: bool,
    last_render_us: u64,
    last_diagnose_result: Option<String>,
    updater: Option<crate::update::Updater>,
    update_key: Option<UpdateKey>,
    /// 画面に通知済みの、更新の適用失敗の回数（UpdateStatus::apply_failures）。
    update_failures_seen: u32,
    update_gate: std::sync::Arc<crate::update::UpdateGate>,
    runtime_tray: std::sync::Arc<std::sync::Mutex<Option<crate::shell::TraySession>>>,
    recovery_enabled: bool,
    recovery_steamvr_only: bool,
    runtime_numbers: Vec<Entity<InputState>>,
    number_subscriptions: Vec<Subscription>,
    overlay_numbers: Vec<Entity<InputState>>,
    overlay_number_subscriptions: Vec<Subscription>,
    detail_subscriptions: Vec<Subscription>,
    allowlist: Vec<String>,
    allowlist_input: Entity<InputState>,
    allowlist_error: Option<&'static str>,
    saved_draft: Option<SettingsDraft>,
    saved_shared_base: Option<ditovr_core::vr::settings_page::SettingsValues>,
    footer_dirty: bool,
    footer_motion: Fade,
    notice: bool,
    // pageは選択先、panel.visibleは退出アニメーション後に切り替わる表示中ページ。
    page: usize,
    panel: Panel,
    nav_motion: Spring,
    mode_motion: Spring,
    detail_motion: Fade,
    file_motion: Fade,
    feedback_motion: Fade,
    theme_swap: Fade,
    volume_motion: Spring,
    volume_value: f32,
    toggles: [Spring; Toggle::ALL.len()],
    nav_hover: [Fade; 5],
    mode_hover: [Fade; 2],
    mode_width: Rc<Cell<f32>>,
    volume_width: Rc<Cell<f32>>,
    detail_height: Rc<Cell<f32>>,
    file_height: Rc<Cell<f32>>,
    sections: settings::CollapsibleState,
    section_motions: [Fade; settings::CollapsibleSection::ALL.len()],
    section_heights: [Rc<Cell<f32>>; settings::CollapsibleSection::ALL.len()],
    dark: bool,
    reduced: bool,
    paused: bool,
    sound_only: bool,
    sound: Sound,
    file: Option<PathBuf>,
    volume: Entity<SliderState>,
    volume_focus: FocusHandle,
    scroll: ScrollHandle,
    overlay_mode: Entity<Choice>,
    overlay_anchor: Entity<Choice>,
    receive: Entity<Choice>,
    source: Entity<Choice>,
    detail_inputs: Option<DetailInputs>,
    inactive_input_focus: Option<FocusHandle>,
    details: bool,
    discord: bool,
    overlay: bool,
    auto_exit: bool,
    demo_bot: bool,
    playing: bool,
    picking: bool,
    message: String,
    error: bool,
    tests: usize,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        theme::apply(true, window, cx);
        let reduced = theme::windows_reduces_motion();
        let volume_number =
            ditovr_core::config::schema::SettingKey::NotificationVolume.number_spec();
        let volume = cx.new(|_| {
            SliderState::new()
                .min(volume_number.min as f32)
                .max(volume_number.max as f32)
                .step(1.)
                .default_value(
                    (ditovr_core::config::schema::SettingKey::NotificationVolume.default_f64()
                        * volume_number.config_divisor) as f32,
                )
        });
        cx.set_global(MotionSettings(reduced));
        let overlay_mode = cx.new(|cx| {
            Choice::new(
                settings::overlay_mode_options()
                    .iter()
                    .map(|option| option.label)
                    .collect(),
                0,
                cx,
            )
        });
        let overlay_subscription =
            cx.subscribe(&overlay_mode, |_, _, _: &ChoiceEvent, cx| cx.notify());
        let overlay_anchor = cx.new(|cx| {
            Choice::new(
                settings::overlay_anchor_options()
                    .iter()
                    .map(|option| option.label)
                    .collect(),
                0,
                cx,
            )
        });
        let overlay_anchor_subscription =
            cx.subscribe(&overlay_anchor, |_, _, _: &ChoiceEvent, cx| cx.notify());
        let receive = cx.new(|cx| {
            Choice::new(
                ditovr_core::config::schema::RECEIVE_MODE_OPTIONS
                    .iter()
                    .map(|option| option.label)
                    .collect(),
                0,
                cx,
            )
        });
        let source = cx.new(|cx| Choice::new(vec!["オフ", "標準の通知音", "音声ファイル"], 1, cx));
        let allowlist_input = cx.new(|cx| InputState::new(window, cx));
        let allowlist_subscription = cx.subscribe_in(
            &allowlist_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { secondary: false } => this.add_allowed_channel(window, cx),
                InputEvent::Change => {
                    this.allowlist_error = None;
                    cx.notify();
                }
                _ => {}
            },
        );
        let source_subscription = cx.subscribe(&source, |this, _, event: &ChoiceEvent, cx| {
            this.set_sound(match event.0 {
                0 => Sound::Silent,
                2 => Sound::File,
                _ => Sound::Chime,
            });
            cx.notify();
        });
        let receive_subscription = cx.subscribe(&receive, |_, _, _: &ChoiceEvent, cx| cx.notify());
        let subscription = cx.subscribe(&volume, |this, _, event: &SliderEvent, cx| {
            let SliderEvent::Change(value) = event;
            this.volume_value = value.end();
            // ドラッグはポインターへ即時追従し、キー操作だけをばねで補間する。
            this.volume_motion.snap(value.end(), Instant::now());
            cx.notify();
        });
        let activation_subscription = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                if let Some(focus) = this.inactive_input_focus.take() {
                    window.focus(&focus);
                }
            } else if this
                .runtime_numbers
                .iter()
                .any(|input| input.focus_handle(cx).is_focused(window))
                || this
                    .overlay_numbers
                    .iter()
                    .any(|input| input.focus_handle(cx).is_focused(window))
                || this.allowlist_input.focus_handle(cx).is_focused(window)
                || this.detail_inputs.as_ref().is_some_and(|inputs| {
                    inputs.client_id.focus_handle(cx).is_focused(window)
                        || inputs
                            .credentials
                            .iter()
                            .any(|input| input.focus_handle(cx).is_focused(window))
                })
            {
                // gpui-component 0.5.1 hides an inactive input's cursor but keeps
                // its 500 ms blink task alive. Blur cancels it via on_blur;
                // restore the same field on activation, retaining text/selection.
                this.inactive_input_focus = window.focused(cx);
                window.blur();
            }
        });
        let mut view = Self {
            runtime: None,
            runtime_view: None,
            runtime_busy: false,
            runtime_saving: false,
            runtime_reload: false,
            dev_mode: false,
            overlay_trace: false,
            last_render_us: 0,
            last_diagnose_result: None,
            updater: None,
            update_key: None,
            update_failures_seen: 0,
            update_gate: Default::default(),
            runtime_tray: Default::default(),
            recovery_enabled: false,
            recovery_steamvr_only: true,
            runtime_numbers: vec![],
            number_subscriptions: vec![],
            overlay_numbers: vec![],
            overlay_number_subscriptions: vec![],
            detail_subscriptions: vec![],
            allowlist: vec![],
            allowlist_input,
            allowlist_error: None,
            saved_draft: None,
            saved_shared_base: None,
            footer_dirty: false,
            footer_motion: Fade::new(0.),
            notice: false,
            page: PAGE_NOTIFICATION,
            panel: Panel::new(),
            nav_motion: Spring::selection(0.),
            mode_motion: Spring::selection(0.),
            detail_motion: Fade::new(0.),
            file_motion: Fade::new(0.),
            feedback_motion: Fade::new(1.),
            theme_swap: Fade::new(1.),
            volume_motion: Spring::new(60., 400., 32.),
            volume_value: 60.,
            toggles: [true, false, false, reduced, false, false, false, true].map(Spring::thumb),
            nav_hover: [Fade::new(0.); 5],
            mode_hover: [Fade::new(0.); 2],
            mode_width: Rc::new(Cell::new(704.)),
            volume_width: Rc::new(Cell::new(0.)),
            detail_height: Rc::new(Cell::new(348.)),
            file_height: Rc::new(Cell::new(82.)),
            sections: settings::CollapsibleState::default(),
            section_motions: settings::CollapsibleSection::ALL
                .map(|section| Fade::new(section.default_open() as u8 as f32)),
            section_heights: settings::CollapsibleSection::ALL
                .map(|section| Rc::new(Cell::new(section.initial_height()))),
            dark: true,
            reduced,
            paused: false,
            sound_only: false,
            sound: Sound::Chime,
            file: None,
            volume,
            volume_focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            overlay_mode,
            overlay_anchor,
            receive,
            source,
            detail_inputs: None,
            inactive_input_focus: None,
            details: false,
            discord: true,
            overlay: false,
            auto_exit: false,
            demo_bot: false,
            playing: false,
            picking: false,
            message: "設定はこのウィンドウの中だけで保持されます。".into(),
            error: false,
            tests: 0,
            _subscriptions: vec![
                subscription,
                source_subscription,
                receive_subscription,
                overlay_subscription,
                overlay_anchor_subscription,
                activation_subscription,
                allowlist_subscription,
            ],
        };
        view.init_runtime(window, cx);
        view.commit_draft(cx);
        view
    }

    fn p(&self) -> Palette {
        Palette::new(self.dark)
    }

    fn note(&self, text: impl Into<SharedString>) -> AnyElement {
        div()
            .text_size(px(12.))
            .text_color(rgb(self.p().muted))
            .line_height(px(21.6))
            .child(text.into())
            .into_any_element()
    }

    fn heading(&self, text: &str) -> AnyElement {
        div()
            .text_size(px(25.))
            .line_height(px(37.5))
            .font_weight(FontWeight::SEMIBOLD)
            .mb_6()
            .child(text.to_owned())
            .into_any_element()
    }

    fn feedback(&mut self, text: impl Into<String>, error: bool, cx: &mut Context<Self>) {
        self.message = text.into();
        self.error = error;
        self.notice = true;
        let now = Instant::now();
        self.feedback_motion.set(0., 0., now);
        self.feedback_motion.set(1., 0.15, now);
        cx.notify();
    }

    fn set_sound(&mut self, sound: Sound) {
        let now = Instant::now();
        self.sound = sound;
        self.file_motion.set(
            if sound == Sound::File { 1. } else { 0. },
            if self.reduced { 0. } else { 0.35 },
            now,
        );
    }

    // The inner panel retains its natural layout. Only the outer clip changes
    // height, so text and icons never stretch. Measurements follow wrapped Japanese.
    fn reveal(&self, content: AnyElement, progress: f32, measured: Rc<Cell<f32>>) -> AnyElement {
        let height = measured.get();
        reveal_outer_container()
            .when(progress < 0.9999, |e| e.h(px(height * progress)))
            .child(
                reveal_inner_container().child(content).child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, _, _, _| {
                            measured.set(bounds.size.height.into());
                        },
                    )
                    .absolute()
                    .inset_0(),
                ),
            )
            .into_any_element()
    }

    fn pick_file(&mut self, cx: &mut Context<Self>) {
        if self.picking {
            return;
        }
        self.picking = true;
        cx.notify();
        cx.spawn(async move |view, cx| {
            // rfd's async Windows implementation owns a fresh STA thread. GPUI's
            // shared executor may already be MTA, where the sync picker fails.
            let selected = rfd::AsyncFileDialog::new()
                .set_title("通知音を選ぶ")
                .add_filter("音声ファイル", &["mp3", "wav", "ogg"])
                .pick_file()
                .await
                .map(|file| file.path().to_path_buf());
            let _ = view.update(cx, |this, cx| {
                this.picking = false;
                if let Some(path) = selected {
                    this.file = Some(path);
                    this.set_sound(Sound::File);
                    this.feedback("音声ファイルを選びました。", false, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn test(&mut self, audio_only: bool, cx: &mut Context<Self>) {
        if self.runtime.is_some() {
            self.runtime_action(if audio_only { "audition" } else { "test" }, cx);
            return;
        }
        if self.playing {
            return;
        }
        let volume = self.volume_value;
        let sound = self.sound;
        if sound == Sound::Silent && (audio_only || self.sound_only) {
            self.feedback(
                "音のみで試すには、標準音か音声ファイルを選んでください。",
                true,
                cx,
            );
            return;
        }
        if sound != Sound::Silent && volume <= 0. {
            self.feedback("音量が0%です。音量を上げてから試してください。", true, cx);
            return;
        }
        if sound == Sound::File && self.file.is_none() {
            self.feedback(
                "音声ファイルが未選択です。「ファイルを選ぶ」から選んでください。",
                true,
                cx,
            );
            return;
        }
        if self.paused && !audio_only {
            self.feedback(
                "デモを一時停止中です。再開してから通知を試してください。",
                true,
                cx,
            );
            return;
        }
        if sound == Sound::Silent {
            self.tests += 1;
            self.feedback(
                "表示テストが完了しました。音はオフです。外部には送信していません。",
                false,
                cx,
            );
            return;
        }
        let file = self.file.clone();
        self.playing = true;
        self.feedback("このPCで試聴しています…（最大4秒）", false, cx);
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { audio::play(sound, file, volume) })
                .await;
            let _ = view.update(cx, |this, cx| {
                this.playing = false;
                match result {
                    Ok(()) => {
                        this.tests += 1;
                        this.feedback(
                            "再生処理が完了しました。Discord・XSOverlayには送信していません。",
                            false,
                            cx,
                        );
                    }
                    Err(message) => this.feedback(message, true, cx),
                }
            });
        })
        .detach();
    }

    // Retain the production VR monogram; only the tile and optical padding
    // adapt to this UI. Notification actions still use the bell symbol.
    fn app_mark(&self, size: f32) -> AnyElement {
        let p = self.p();
        div()
            .size(px(size))
            .flex_shrink_0()
            .rounded(px(size / 4.))
            .bg(rgb(p.brand))
            .border_1()
            .border_color(rgb(p.brand_edge))
            .flex()
            .items_center()
            .justify_center()
            .child(
                svg()
                    .path("ditovr/vr-mark.svg")
                    .w(px(size * 0.74))
                    .h(px(size * 0.55))
                    .text_color(rgb(0xffffff)),
            )
            .into_any_element()
    }

    fn header(&self, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .w_full()
            .justify_between()
            .gap_3()
            .flex_wrap()
            .child(
                h_flex().gap_3().child(self.app_mark(36.)).child(
                    v_flex().gap_1().child(
                        div()
                            .text_size(px(21.))
                            .line_height(px(27.3))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("DiToVR"),
                    ),
                ),
            )
            // Connection start/stop belongs to the Connection page.
            .child(
                h_flex().gap(px(6.)).child(
                    Button::new("theme")
                        .ghost()
                        .disabled(self.runtime_saving)
                        .font_size(12.)
                        .icon(
                            Icon::new(if self.dark {
                                IconName::Sun
                            } else {
                                IconName::Moon
                            })
                            .rotate(radians(if self.reduced {
                                0.
                            } else {
                                (self.theme_swap.value(Instant::now()) - 1.)
                                    * std::f32::consts::FRAC_PI_2
                            })),
                        )
                        .label(if self.dark {
                            ditovr_core::config::schema::THEME_OPTIONS
                                .iter()
                                .find(|o| {
                                    o.value
                                        == ditovr_core::config::schema::ChoiceValue::Theme(
                                            ditovr_core::config::ThemePreference::Light,
                                        )
                                })
                                .map_or("ライト", |o| o.label)
                        } else {
                            ditovr_core::config::schema::THEME_OPTIONS
                                .iter()
                                .find(|o| {
                                    o.value
                                        == ditovr_core::config::schema::ChoiceValue::Theme(
                                            ditovr_core::config::ThemePreference::Dark,
                                        )
                                })
                                .map_or("ダーク", |o| o.label)
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_theme(window, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    fn nav(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.p();
        let now = Instant::now();
        h_flex()
            .relative()
            .w_full()
            .pb(px(10.))
            .gap(px(8.))
            .border_b_1()
            .border_color(rgb(p.line))
            .children(PAGES.iter().enumerate().map(|(i, name)| {
                let hover = self.nav_hover[i].value(now);
                div().w(px(PAGE_WIDTHS[i])).flex_shrink_0().child(
                    Button::new(("nav", i))
                        .ghost()
                        .small()
                        .rounded_none()
                        .w_full()
                        .label(*name)
                        .bg(Hsla::from(rgb(p.hover)).opacity(hover))
                        .text_color(rgb(if self.page == i { p.text } else { p.muted }))
                        .on_hover(cx.listener(move |this, hovered, _, cx| {
                            this.nav_hover[i].set(*hovered as u8 as f32, 0.2, Instant::now());
                            cx.notify();
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.page != i {
                                let now = Instant::now();
                                this.page = i;
                                this.scroll.set_offset(point(px(0.), px(0.)));
                                this.nav_motion.set(i as f32, now, this.reduced);
                                this.overlay_mode.update(cx, |s, cx| s.close(cx));
                                this.overlay_anchor.update(cx, |s, cx| s.close(cx));
                                this.receive.update(cx, |s, cx| s.close(cx));
                                this.source.update(cx, |s, cx| s.close(cx));
                                this.panel.select(i, now, this.reduced);
                                cx.notify();
                            }
                        })),
                )
            }))
            .child(
                div()
                    .absolute()
                    .bottom_0()
                    .left(px(nav_geometry(self.nav_motion.value(now)).0))
                    .w(px(nav_geometry(self.nav_motion.value(now)).1))
                    .h(px(2.))
                    .bg(rgb(p.blue)),
            )
            .into_any_element()
    }

    fn status(&self) -> AnyElement {
        let p = self.p();
        h_flex()
            .gap(px(18.))
            .flex_wrap()
            .pt(px(12.))
            .child(
                div()
                    .text_size(px(12.))
                    .px(px(7.))
                    .py(px(3.))
                    .line_height(px(20.))
                    .rounded(px(4.))
                    .bg(rgb(p.hover))
                    .text_color(rgb(p.muted))
                    .child(if self.runtime_view.as_ref().is_some_and(|v| v.preview) {
                        "プレビュー"
                    } else {
                        "通常"
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().size(px(5.)).rounded_full().bg(rgb(if self.discord {
                        p.good
                    } else {
                        p.muted
                    })))
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(20.))
                            .text_color(rgb(p.muted))
                            .child(if self.discord {
                                "Discord  接続済み"
                            } else {
                                "Discord  未接続"
                            }),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().size(px(5.)).rounded_full().bg(rgb(if self.overlay {
                        p.good
                    } else {
                        p.muted
                    })))
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(20.))
                            .text_color(rgb(p.muted))
                            .child(match self.runtime_view.as_ref().map(|v| v.overlay_status) {
                                Some(status)
                                    if status.route
                                        == Some(ditovr_core::vr::routing::OverlayRoute::Native) =>
                                {
                                    if status.ready {
                                        "OpenVR  接続済み"
                                    } else {
                                        "OpenVR  未接続"
                                    }
                                }
                                _ if self.overlay => "XSOverlay  接続済み",
                                _ => "XSOverlay  未接続",
                            }),
                    ),
            )
            .when(self.paused, |e| {
                e.child(self.note(if self.runtime.is_some() {
                    "停止中"
                } else {
                    "一時停止中"
                }))
            })
            .into_any_element()
    }

    fn modes(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.p();
        let now = Instant::now();
        let t = self.mode_motion.value(now);
        let width = (self.mode_width.get() - 10.) / 2.;
        let measure = self.mode_width.clone();
        let view = cx.entity().downgrade();
        div()
            .relative()
            .flex()
            .gap(px(10.))
            .w_full()
            .min_w_0()
            .child(
                div()
                    .absolute()
                    .rounded(px(7.))
                    .bg(rgb(p.hover))
                    .border_1()
                    .border_color(rgb(p.blue))
                    .left(px((width + 10.) * t))
                    .top_0()
                    .w(px(width))
                    .h(px(54.)),
            )
            .children(
                ditovr_core::config::schema::NOTIFICATION_SOUND_ONLY_OPTIONS
                    .iter()
                    .enumerate()
                    .map(|(i, option)| {
                        let sound_only = matches!(
                            option.value,
                            ditovr_core::config::schema::ChoiceValue::Bool(true)
                        );
                        let fill = if i == 0 { 1. - t } else { t };
                        let hover = self.mode_hover[i].value(now);
                        Button::new(("mode", i))
                            .ghost()
                            .flex_1()
                            .min_w_0()
                            .small()
                            .pr(px(35.))
                            .rounded(px(7.))
                            .relative()
                            .h(px(54.))
                            .bg(Hsla::from(rgb(p.hover)).opacity(hover * 0.35))
                            .border_1()
                            .border_color(Hsla::from(rgb(p.line)).opacity(1. - fill.clamp(0., 1.)))
                            .label(option.label)
                            .icon(if sound_only {
                                Icon::empty().path("ditovr/headphones.svg")
                            } else {
                                Icon::new(IconName::Bell)
                            })
                            .overlay(
                                div()
                                    .absolute()
                                    .right(px(15.))
                                    .size(px(16.))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(rgb(motion::mix(p.input, p.blue, fill)))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        div()
                                            .size(px(8. * fill.clamp(0., 1.)))
                                            .rounded_full()
                                            .bg(rgb(p.blue)),
                                    ),
                            )
                            .on_hover(cx.listener(move |this, hovered, _, cx| {
                                this.mode_hover[i].set(*hovered as u8 as f32, 0.2, Instant::now());
                                cx.notify();
                            }))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.sound_only = sound_only;
                                this.mode_motion.set(i as f32, Instant::now(), this.reduced);
                                cx.notify();
                            }))
                    }),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let width: f32 = bounds.size.width.into();
                        if (measure.replace(width) - width).abs() > 0.1 {
                            let view = view.clone();
                            window.on_next_frame(move |_, cx| {
                                let _ = view.update(cx, |_, cx| cx.notify());
                            });
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .into_any_element()
    }

    fn row(&self, title: &str, description: &str, action: impl IntoElement) -> AnyElement {
        row_container(self.p().line)
            .child(
                row_text_column()
                    .child(div().w_full().min_w_0().child(title.to_owned()))
                    .when(!description.is_empty(), |e| {
                        e.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .child(self.note(description.to_owned())),
                        )
                    }),
            )
            .child(row_action_container().child(action))
            .into_any_element()
    }

    fn behavior(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        use crate::settings::CollapsibleSection;
        use ditovr_core::config::schema::{self, SettingGroup, SettingKey};

        self.ensure_runtime_numbers(window, cx);
        let p = self.p();
        let has_runtime = self.runtime.is_some();
        let recovery_group = SettingGroup::RecoveryAndStartup;
        let auto_exit_spec = schema::spec(SettingKey::AutoExitWithVr);

        v_flex()
            .w_full()
            .min_w_0()
            .gap(px(16.))
            .child(self.heading("動作設定"))
            .when(has_runtime, |e| {
                e.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap(px(10.))
                        .child(self.collapsible_section(
                            CollapsibleSection::RecoveryStartupCore,
                            Some("01"),
                            recovery_group.label(),
                            recovery_group.description(),
                            |this, cx| {
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_0()
                                    .child(this.recovery_core_row(cx))
                                    .child(this.row(
                                        auto_exit_spec.label,
                                        auto_exit_spec.description,
                                        this.toggle(Toggle::AutoExit, cx),
                                    ))
                                    .into_any_element()
                            },
                            cx,
                        ))
                        .child(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .pt(px(8.))
                                .border_t_1()
                                .border_color(rgb(p.line))
                                .child(self.collapsible_section(
                                    CollapsibleSection::RecoveryDetails,
                                    None,
                                    "自動復旧の詳細",
                                    "SteamVR 起動中のみ・待機時間・最大回数・状態と手動操作",
                                    |this, cx| this.recovery_details_body(window, cx),
                                    cx,
                                )),
                        ),
                )
            })
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .when(has_runtime, |e| {
                        e.pt(px(10.)).border_t_1().border_color(rgb(p.line))
                    })
                    .child(self.collapsible_section(
                        CollapsibleSection::AppDetails,
                        None,
                        "表示・アップデートの詳細",
                        "動きを控える・自動アップデート・更新の確認",
                        |this, cx| {
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .gap_0()
                                .child(this.row(
                                    "動きを控える",
                                    "移動や伸縮のアニメーションを抑えます。",
                                    this.toggle(Toggle::ReducedMotion, cx),
                                ))
                                // In the selected runtime UI, connection start/stop has one home:
                                // the Connection page. Keep the standalone demo's pause control.
                                .when(!has_runtime, |e| {
                                    e.child(this.row(
                                        "通知の一時停止",
                                        "デモの通知テストを一時停止。音の試聴は利用できます。",
                                        this.toggle(Toggle::Pause, cx),
                                    ))
                                })
                                .child(this.update_section(cx))
                                .into_any_element()
                        },
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .pt(px(12.))
                    .border_t_1()
                    .border_color(rgb(p.line))
                    .justify_between()
                    .items_center()
                    .gap_4()
                    .flex_wrap()
                    .child(div().flex_1().min_w_0().child(self.note(
                        if self.runtime_view.as_ref().is_some_and(|v| !v.preview) {
                            "×でトレイに格納します。通知の転送は続きます。"
                        } else {
                            "プレビューの設定は、この起動中だけ保持します。"
                        },
                    )))
                    .when(has_runtime, |e| e.child(self.quit_button(cx))),
            )
            .into_any_element()
    }

    fn diagnostics(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::settings::DiagnosticsItem;
        use ditovr_core::config::OverlayMode;
        use ditovr_core::vr::routing::{OverlayReason, OverlayRoute};

        let p = self.p();
        let preview = self.runtime_view.as_ref().is_some_and(|v| v.preview);
        let discord_text = if self.discord {
            "Discord: 接続済み"
        } else if self.paused {
            "Discord: 停止中"
        } else {
            "Discord: 未接続"
        };
        let (overlay_text, overlay_ok) = match self
            .runtime_view
            .as_ref()
            .map(|v| (v.overlay_mode, v.overlay_status))
        {
            Some((OverlayMode::Disabled, _)) => ("通知オーバーレイ: 無効", true),
            Some((_, status)) if status.reason == OverlayReason::DiagnosticOnly => {
                ("通知オーバーレイ: 受信診断のみ", true)
            }
            Some((_, status)) if status.route == Some(OverlayRoute::Native) => (
                if status.ready {
                    "OpenVR（ネイティブ）: 接続済み"
                } else {
                    "OpenVR（ネイティブ）: 未接続"
                },
                status.ready,
            ),
            Some((_, status)) if status.route == Some(OverlayRoute::Xsoverlay) => (
                if status.ready {
                    "XSOverlay: 接続済み"
                } else {
                    "XSOverlay: 未接続"
                },
                status.ready,
            ),
            _ if self.overlay => ("XSOverlay: 接続済み", true),
            _ => ("通知オーバーレイ: 未接続", false),
        };
        let connection_summary = if preview {
            "プレビュー"
        } else if self.paused {
            "停止中"
        } else if self.discord && overlay_ok {
            "接続中"
        } else {
            "待機中"
        };
        let (received, sent) = self
            .runtime_view
            .as_ref()
            .map_or((self.tests as u64, self.tests as u64), |v| {
                (v.received, v.sent)
            });
        let conflict_warning = self
            .runtime_view
            .as_ref()
            .and_then(|v| v.conflict_warning.as_deref());
        let (latest_text, latest_is_error, latest_label) = if self.error {
            (self.message.clone(), true, "エラー")
        } else if let Some(warning) = conflict_warning {
            (warning.to_owned(), false, "注意")
        } else if !self.message.is_empty() {
            (self.message.clone(), false, "正常")
        } else {
            ("異常はありません。".to_owned(), false, "正常")
        };

        let visible = settings::visible_diagnostics_items(self.dev_mode);
        let normal_rows: Vec<AnyElement> = visible
            .iter()
            .copied()
            .filter(|item| DiagnosticsItem::NORMAL.contains(item))
            .map(|item| match item {
                DiagnosticsItem::ConnectionStatus => self.row(
                    item.label(),
                    &format!("{discord_text} / {overlay_text}"),
                    self.note(connection_summary),
                ),
                DiagnosticsItem::NotificationCounts => self.row(
                    item.label(),
                    "この起動中に受信して VR へ表示した通知の累計です。",
                    self.note(settings::format_notification_counts(received, sent)),
                ),
                DiagnosticsItem::LatestStatus => {
                    let badge = if latest_is_error {
                        div()
                            .text_size(px(12.))
                            .line_height(px(21.6))
                            .text_color(rgb(if self.dark { 0xffb4ab } else { 0xaa3026 }))
                            .child(latest_label)
                            .into_any_element()
                    } else {
                        self.note(latest_label)
                    };
                    self.row(item.label(), &latest_text, badge)
                }
                _ => div().into_any_element(),
            })
            .collect();
        let dev_items: Vec<DiagnosticsItem> = visible
            .into_iter()
            .filter(|item| DiagnosticsItem::DEV.contains(item))
            .collect();

        v_flex()
            .w_full()
            .min_w_0()
            .gap_0()
            .child(self.heading("診断"))
            .children(normal_rows)
            // 開発用の表示は --dev / DITOVR_DEV=1 の起動時のみ描画する（通常起動では案内も行わない）。
            .when(!dev_items.is_empty(), |e| {
                e.child(self.dev_diagnostics_section(p, &dev_items, cx))
            })
            .into_any_element()
    }

    fn dev_diagnostics_section(
        &self,
        p: Palette,
        items: &[settings::DiagnosticsItem],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::settings::DiagnosticsItem;

        let uses_saved_settings = self.runtime_view.as_ref().is_some_and(|v| !v.preview);
        let build_info = format!(
            "v{} ({}) · GPUI {} / gpui-component {}",
            env!("CARGO_PKG_VERSION"),
            build_kind_label(),
            GPUI_VERSION,
            GPUI_COMPONENT_VERSION,
        );
        let storage_detail = if uses_saved_settings {
            let path = self
                .runtime
                .as_ref()
                .map(|r| r.config_path().display().to_string())
                .unwrap_or_else(|| "この PC に保存した設定を使用します。".to_owned());
            if self.runtime.as_ref().is_some_and(|r| r.is_debug()) {
                format!("{path}（-debug: 受信診断のみ）")
            } else {
                path
            }
        } else {
            "設定はこの起動中のみ保持し、外部には接続しません。".to_owned()
        };
        let (received, sent, tests) = self
            .runtime_view
            .as_ref()
            .map_or((0, 0, self.tests as u64), |v| (v.received, v.sent, v.tests));

        let rows: Vec<AnyElement> = items
            .iter()
            .copied()
            .map(|item| match item {
                DiagnosticsItem::DevBuildInfo => {
                    self.row(item.label(), &build_info, self.note("ネイティブ"))
                }
                DiagnosticsItem::DevStorageAndNetwork => self.row(
                    item.label(),
                    &storage_detail,
                    self.note(if uses_saved_settings {
                        "利用中"
                    } else {
                        "利用なし"
                    }),
                ),
                DiagnosticsItem::DevAnimationState => self.row(
                    item.label(),
                    "操作時だけ描画します（動きを控える設定の状態）。",
                    self.note(if self.reduced { "抑制中" } else { "有効" }),
                ),
                DiagnosticsItem::DevRenderTiming => self.row(
                    item.label(),
                    "直近のデスクトップ UI 描画時間（VR オーバーレイの描画・転送時間は stderr の診断トレースを参照）",
                    self.note(format!("{:.2} ms", self.last_render_us as f64 / 1000.)),
                ),
                DiagnosticsItem::DevOverlayTrace => self.row(
                    item.label(),
                    "VR オーバーレイの描画・転送・フォーカス追従を stderr（[overlay-trace ...]）へ出力",
                    self.note(if self.overlay_trace { "有効" } else { "無効" }),
                ),
                DiagnosticsItem::DevDetailedCounts => self.row(
                    item.label(),
                    "共通 Core の累積カウンタ",
                    self.note(settings::format_detailed_counts(received, sent, tests)),
                ),
                DiagnosticsItem::DevReceiveTest => {
                    if self.runtime.is_some() {
                        self.dev_receive_test_row(cx)
                    } else {
                        self.row(
                            item.label(),
                            "デモ環境では外部接続を行いません。",
                            Button::new("reset").label("テスト回数をリセット").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.tests = 0;
                                    this.feedback("テスト回数をリセットしました。", false, cx);
                                }),
                            ),
                        )
                    }
                }
                DiagnosticsItem::DevWindowSize => self.row(
                    item.label(),
                    "ウィンドウ幅・高さのレイアウト確認用プリセット",
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .justify_end()
                        .child(Button::new("compact-window").label("小さく").on_click(
                            cx.listener(|_, _, window, _| {
                                window.resize(size(px(640.), px(640.)));
                            }),
                        ))
                        .child(Button::new("standard-window").label("標準に戻す").on_click(
                            cx.listener(|this, _, window, _| {
                                window.resize(size(
                                    px(760.),
                                    px(if this.runtime.is_some() { 800. } else { 900. }),
                                ));
                            }),
                        ))
                        .child(
                            Button::new("wide-window")
                                .label("広く")
                                .on_click(cx.listener(|_, _, window, _| {
                                    window.resize(size(px(1000.), px(800.)));
                                })),
                        ),
                ),
                _ => div().into_any_element(),
            })
            .collect();

        v_flex()
            .w_full()
            .min_w_0()
            .pt(px(24.))
            .gap_0()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .flex_wrap()
                    .pb(px(8.))
                    .border_b_1()
                    .border_color(rgb(p.line))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("開発用の表示"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .child(self.note("--dev / DITOVR_DEV=1")),
                    ),
            )
            .children(rows)
            .into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_started = Instant::now();
        if self.runtime_reload {
            // Coreからの保存結果を反映してから編集基準を更新し、保存欄の点滅を防ぐ。
            self.runtime_reload = false;
            if let Some(v) = self.runtime_view.clone() {
                self.apply_runtime(&v, window, cx);
                self.commit_draft(cx);
            }
        }
        let p = self.p();
        let now = Instant::now();
        let dirty = self.is_dirty(cx);
        // 編集の有無と更新の確定の判断は、入力を変更するのと同じUIスレッドで行う（UpdateGate）。
        self.update_gate
            .publish_editing(self.is_editing_for_update(cx));
        self.sync_shared_draft(cx);
        if dirty != self.footer_dirty {
            if dirty && !self.error && !self.runtime_busy {
                self.notice = false;
            }
            self.footer_dirty = dirty;
            self.footer_motion
                .set(dirty as u8 as f32, if dirty { 0.28 } else { 0.18 }, now);
        }
        self.panel.advance(now, self.reduced);
        let active = self.panel.active(now)
            || self.footer_motion.active(now)
            || self.nav_motion.active(now)
            || self.mode_motion.active(now)
            || self.detail_motion.active(now)
            || self.file_motion.active(now)
            || self.section_motions.iter().any(|f| f.active(now))
            || self.feedback_motion.active(now)
            || self.theme_swap.active(now)
            || self.volume_motion.active(now)
            || self.toggles.iter().any(|s| s.active(now))
            || self.nav_hover.iter().any(|s| s.active(now))
            || self.mode_hover.iter().any(|s| s.active(now));
        // 静止時はフレームを要求しない。常駐中にアニメーションを回し続けないため。
        if active {
            window.request_animation_frame();
        }
        let displayed_volume = self.volume_motion.value(now).clamp(0., 100.);
        if (self.volume.read(cx).value().end() - displayed_volume).abs() > 0.0001 {
            self.volume.update(cx, |slider, cx| {
                slider.set_value(displayed_volume, window, cx)
            });
        }
        let content = match self.panel.visible {
            PAGE_OVERLAY => self.refined_overlay_page(window, cx),
            PAGE_CONNECTIONS => self.connections(cx),
            PAGE_BEHAVIOR => self.behavior(window, cx),
            PAGE_DIAGNOSTICS => self.diagnostics(cx),
            _ => self.refined_home(window, cx),
        };
        let offset = self.panel.offset.value(now);
        let content = animated_page_container()
            .id("animated-page")
            .left(px(offset))
            .opacity(self.panel.opacity.value(now))
            .child(content)
            .when(self.runtime_saving, |e| {
                e.capture_any_mouse_down(|_, _, cx| cx.stop_propagation())
                    .capture_any_mouse_up(|_, _, cx| cx.stop_propagation())
                    .capture_key_down(|_, _, cx| cx.stop_propagation())
            })
            .when(self.panel.visible != self.page, |e| {
                e.capture_any_mouse_down(|_, _, cx| cx.stop_propagation())
                    .capture_any_mouse_up(|_, _, cx| cx.stop_propagation())
                    .capture_key_down(|_, _, cx| cx.stop_propagation())
            });
        let mouse_down_gate = self.update_gate.clone();
        let mouse_up_gate = self.update_gate.clone();
        let key_gate = self.update_gate.clone();
        let rendered = div()
            .id("workspace")
            .size_full()
            .bg(rgb(p.canvas))
            .text_color(rgb(p.text))
            .font_family("Yu Gothic UI")
            .text_size(px(14.))
            .line_height(px(22.4))
            .capture_any_mouse_down(move |_, _, cx| {
                if mouse_down_gate.is_committed() {
                    cx.stop_propagation();
                }
            })
            .capture_any_mouse_up(move |_, _, cx| {
                if mouse_up_gate.is_committed() {
                    cx.stop_propagation();
                }
            })
            .capture_key_down(move |_, _, cx| {
                if key_gate.is_committed() {
                    cx.stop_propagation();
                }
            })
            .child(
                v_flex()
                    .size_full()
                    .child(
                        TitleBar::new()
                            .h(px(38.))
                            .bg(rgb(p.canvas))
                            .border_color(rgb(p.line))
                            .child(
                                h_flex().gap_2().child(self.app_mark(18.)).child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(rgb(p.muted))
                                        .child("DiToVR"),
                                ),
                            ),
                    )
                    .child(
                        v_flex()
                            .px(px(28.))
                            .pt(px(20.))
                            .child(
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .mb(px(14.))
                                    .child(self.header(cx)),
                            )
                            .child(self.nav(cx))
                            .child(self.status())
                            .when(
                                self.runtime_view.as_ref().is_some_and(|v| v.onboarding),
                                |e| e.child(self.onboarding_banner(cx)),
                            )
                            .when(self.notice, |e| e.child(self.refined_notice(cx))),
                    )
                    .child(
                        v_flex()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .child(
                                div()
                                    .id("page-scroll")
                                    .size_full()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.scroll)
                                    .px(px(28.))
                                    .pt(px(22.))
                                    .pb(px(22.))
                                    .child(content.into_any_element()),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .right_0()
                                    .bottom_0()
                                    .w(px(16.))
                                    .child(
                                        Scrollbar::vertical(&self.scroll)
                                            .scrollbar_show(ScrollbarShow::Always),
                                    ),
                            ),
                    )
                    .when(
                        self.footer_motion.value(now) > 0. || self.footer_motion.active(now),
                        |e| e.child(self.refined_footer(cx)),
                    ),
            );
        self.last_render_us = render_started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        rendered
    }
}

fn startup_options<S: AsRef<str>>(
    args: &[S],
    init_trace: impl FnOnce(&[S]) -> ditovr_core::vr::overlay_trace::DiagnosticFlags,
) -> (
    runtime::Options,
    ditovr_core::vr::overlay_trace::DiagnosticFlags,
) {
    let diag = init_trace(args);
    let has = |name: &str| args.iter().any(|a| a.as_ref() == name);
    let options = runtime::Options {
        preview: has("--ui-preview"),
        setup: has("--setup"),
        launch_mode: if has("--sound-only") {
            Some(true)
        } else if has("--normal") {
            Some(false)
        } else {
            None
        },
        debug: has("-debug") || has("--debug"),
        dev: diag.dev_panel,
        overlay_trace: diag.overlay_trace,
    };
    (options, diag)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        ditovr_core::system::init_display_scaling();
        ditovr_core::system::attach_console();
        println!("{HELP_TEXT}");
        return;
    }
    // OpenVR 接続・UI 起動より先に 1 回だけ起動引数と環境変数を確定させ、
    // オーバーレイ診断トレースの有効状態を Core へ反映する。
    let (options, diag) = startup_options(&args, |args| {
        ditovr_core::vr::overlay_trace::init_from_startup(args)
    });
    ditovr_core::system::init_display_scaling();
    if args.iter().any(|a| a == "--unregister-startup") {
        if !options.preview && !options.debug {
            let code = runtime::unregister_steamvr_startup();
            if code != 0 {
                std::process::exit(code);
            }
        }
        return;
    }
    // 通常起動と --debug は Discord RPC を共有するため同時に起動しない。プレビューは別名。
    let _instance = match shell::single_instance(options.preview) {
        Some(guard) => guard,
        None => return,
    };
    eprintln!("{}", startup_version_line());
    ditovr_core::vr::overlay_trace::log_startup(diag);
    #[cfg(not(feature = "microsoft-store"))]
    if !options.preview && !options.debug && !update::store_managed() {
        update::cleanup_staged_installers();
    }
    runtime::OPTIONS.set(options).ok();
    Application::new()
        .with_assets(PreviewAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(760.), px(820.)), cx);
            if let Err(error) = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(620.), px(580.))),
                    titlebar: Some(TitlebarOptions {
                        appears_transparent: true,
                        title: Some(shell::WINDOW_TITLE.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                move |window, cx| {
                    let view = cx.new(|cx| Workspace::new(window, cx));
                    cx.new(|cx| Root::new(view, window, cx))
                },
            ) {
                eprintln!("画面を開けませんでした。{error}");
                cx.quit();
                return;
            }
            cx.activate(true);
        });
}

struct PreviewAssets;
impl AssetSource for PreviewAssets {
    fn load(&self, path: &str) -> anyhow::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        let asset: Option<&'static [u8]> = match path {
            "ditovr/vr-mark.svg" => Some(include_bytes!("../assets/vr-mark.svg")),
            "ditovr/headphones.svg" => Some(include_bytes!("../assets/headphones.svg")),
            "ditovr/play.svg" => Some(include_bytes!("../assets/play.svg")),
            "ditovr/pause.svg" => Some(include_bytes!("../assets/pause.svg")),
            "ditovr/file-audio.svg" => Some(include_bytes!("../assets/file-audio.svg")),
            _ => None,
        };
        if let Some(bytes) = asset {
            Ok(Some(std::borrow::Cow::Borrowed(bytes)))
        } else {
            gpui_component_assets::Assets.load(path)
        }
    }
    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        gpui_component_assets::Assets.list(path)
    }
}

// taffy 0.9's compute_block_layout invokes perform_child_layout even under
// RunMode::ComputeSize, which overwrites child bounds to intrinsic width when
// sibling text wraps. Keep auto-height layout wrappers on Display::Flex.
fn reveal_outer_container() -> Div {
    v_flex().w_full().min_w_0().overflow_hidden()
}

fn reveal_inner_container() -> Div {
    v_flex().relative().w_full().min_w_0().flex_shrink_0()
}

fn animated_page_container() -> Div {
    v_flex().relative().w_full().min_w_0()
}

fn row_container(border_color: u32) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap_4()
        .py(px(18.))
        .border_b_1()
        .border_color(rgb(border_color))
}

fn row_text_column() -> Div {
    v_flex().flex_1().min_w_0().gap_2()
}

fn row_action_container() -> Div {
    h_flex()
        .flex_shrink_0()
        .items_center()
        .justify_end()
        .gap_2()
        .flex_wrap()
        .max_w_full()
}

fn nav_geometry(value: f32) -> (f32, f32) {
    let starts = [0., 66., 182., 248., 340.];
    let widths = PAGE_WIDTHS;
    let value = value.clamp(0., (PAGES.len() - 1) as f32);
    let i = (value.floor() as usize).min(PAGES.len() - 2);
    let t = value - i as f32;
    (
        starts[i] + (starts[i + 1] - starts[i]) * t,
        widths[i] + (widths[i + 1] - widths[i]) * t,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        animated_page_container, reveal_inner_container, reveal_outer_container,
        row_action_container, row_container, row_text_column, startup_options,
    };
    use gpui::{
        Display, FlexDirection, FlexWrap, Length, Overflow, Position, Styled, px, relative,
    };

    #[test]
    fn startup_options_enables_overlay_trace_before_overlay_service_init() {
        let args = ["--dev"];
        let (options, diag) = startup_options(&args, |args| {
            ditovr_core::vr::overlay_trace::init_from_startup(args)
        });
        assert!(options.dev);
        assert!(options.overlay_trace);
        assert!(diag.dev_panel);
        assert!(diag.overlay_trace);
        assert!(ditovr_core::vr::overlay_trace::enabled());
        // Simulates OverlayService::start_with_audio calling overlay_trace::init() later.
        ditovr_core::vr::overlay_trace::init();
        assert!(ditovr_core::vr::overlay_trace::enabled());
    }

    #[test]
    fn startup_options_propagates_dev_env_and_trace_env_flags() {
        let (normal, _) = startup_options(&["--setup"], |args| {
            ditovr_core::vr::overlay_trace::resolve_flags(args, None, None)
        });
        assert!(normal.setup);
        assert!(!normal.dev);
        assert!(!normal.overlay_trace);

        let (dev_env, dev_diag) = startup_options(&[] as &[&str], |args| {
            ditovr_core::vr::overlay_trace::resolve_flags(args, Some("1"), None)
        });
        assert!(dev_env.dev && dev_env.overlay_trace);
        assert!(dev_diag.dev_panel && dev_diag.overlay_trace);

        let (trace_only, trace_diag) = startup_options(&[] as &[&str], |args| {
            ditovr_core::vr::overlay_trace::resolve_flags(args, None, Some("1"))
        });
        assert!(!trace_only.dev && trace_only.overlay_trace);
        assert!(!trace_diag.dev_panel && trace_diag.overlay_trace);
    }

    #[test]
    fn row_layout_constrains_text_column_wrapping_and_protects_actions() {
        let mut container = row_container(0);
        let container_style = container.style();
        assert_eq!(container_style.size.width, Some(Length::from(relative(1.))));
        assert_eq!(container_style.min_size.width, Some(Length::from(px(0.))));

        let mut text_column = row_text_column();
        let text_style = text_column.style();
        assert_eq!(text_style.flex_grow, Some(1.));
        assert_eq!(text_style.flex_shrink, Some(1.));
        // min-width: 0 is required so long Japanese descriptions or file paths wrap
        // inside narrow windows (620-776px) instead of pushing actions off the right edge.
        assert_eq!(text_style.min_size.width, Some(Length::from(px(0.))));

        let mut action_container = row_action_container();
        let action_style = action_container.style();
        assert_eq!(action_style.flex_shrink, Some(0.));
        assert_eq!(action_style.flex_wrap, Some(FlexWrap::Wrap));
        assert_eq!(
            action_style.max_size.width,
            Some(Length::from(relative(1.)))
        );
    }

    #[test]
    fn notice_message_column_allows_shrinking_and_wrapping() {
        let mut message = crate::refinement::notice_message_container();
        let style = message.style();
        assert_eq!(style.flex_grow, Some(1.));
        assert_eq!(style.flex_shrink, Some(1.));
        assert_eq!(style.min_size.width, Some(Length::from(px(0.))));
    }

    #[test]
    fn setting_field_description_wraps_without_truncation() {
        let mut column = crate::refinement::field_column();
        let col_style = column.style();
        assert_eq!(col_style.flex_grow, Some(1.));
        assert_eq!(col_style.flex_shrink, Some(1.));
        assert_eq!(col_style.min_size.width, Some(Length::from(px(0.))));

        let mut desc = crate::refinement::field_description_container();
        let desc_style = desc.style();
        assert_eq!(desc_style.size.width, Some(Length::from(relative(1.))));
        assert_eq!(desc_style.min_size.width, Some(Length::from(px(0.))));
        assert_eq!(desc_style.overflow.x, None);
        assert!(
            desc_style
                .text
                .as_ref()
                .and_then(|t| t.white_space)
                .is_none()
        );
        assert!(
            desc_style
                .text
                .as_ref()
                .and_then(|t| t.text_overflow.as_ref())
                .is_none()
        );
    }

    #[test]
    fn volume_slider_wrapper_constrains_width_and_positions_track_backdrop() {
        let mut container = crate::refinement::volume_slider_container();
        let style = container.style();
        assert_eq!(style.display, Some(Display::Flex));
        assert_eq!(style.flex_direction, Some(FlexDirection::Row));
        assert_eq!(style.size.width, Some(Length::from(relative(1.))));
        assert_eq!(style.min_size.width, Some(Length::from(px(0.))));
        assert_eq!(style.position, Some(Position::Relative));

        let mut backdrop = crate::refinement::volume_slider_track_backdrop();
        let backdrop_style = backdrop.style();
        assert_eq!(backdrop_style.position, Some(Position::Absolute));
    }

    #[test]
    fn auto_height_layout_wrappers_use_flex_to_prevent_block_compute_size_shrink() {
        let mut select = crate::controls::select_container();
        let select_style = select.style();
        assert_eq!(select_style.display, Some(Display::Flex));
        assert_eq!(select_style.flex_direction, Some(FlexDirection::Column));
        assert_eq!(select_style.size.width, Some(Length::from(relative(1.))));
        assert_eq!(select_style.min_size.width, Some(Length::from(px(0.))));

        let mut choice = crate::controls::choice_container();
        let choice_style = choice.style();
        assert_eq!(choice_style.display, Some(Display::Flex));
        assert_eq!(choice_style.flex_direction, Some(FlexDirection::Column));
        assert_eq!(choice_style.position, Some(Position::Relative));
        assert_eq!(choice_style.size.width, Some(Length::from(relative(1.))));
        assert_eq!(choice_style.min_size.width, Some(Length::from(px(0.))));

        let mut reveal_outer = reveal_outer_container();
        let outer_style = reveal_outer.style();
        assert_eq!(outer_style.display, Some(Display::Flex));
        assert_eq!(outer_style.flex_direction, Some(FlexDirection::Column));
        assert_eq!(outer_style.size.width, Some(Length::from(relative(1.))));
        assert_eq!(outer_style.min_size.width, Some(Length::from(px(0.))));
        assert_eq!(outer_style.overflow.x, Some(Overflow::Hidden));
        assert_eq!(outer_style.overflow.y, Some(Overflow::Hidden));

        let mut reveal_inner = reveal_inner_container();
        let inner_style = reveal_inner.style();
        assert_eq!(inner_style.display, Some(Display::Flex));
        assert_eq!(inner_style.flex_direction, Some(FlexDirection::Column));
        assert_eq!(inner_style.position, Some(Position::Relative));
        assert_eq!(inner_style.size.width, Some(Length::from(relative(1.))));
        assert_eq!(inner_style.min_size.width, Some(Length::from(px(0.))));
        assert_eq!(inner_style.flex_shrink, Some(0.));

        let mut animated_page = animated_page_container();
        let page_style = animated_page.style();
        assert_eq!(page_style.display, Some(Display::Flex));
        assert_eq!(page_style.flex_direction, Some(FlexDirection::Column));
        assert_eq!(page_style.position, Some(Position::Relative));
        assert_eq!(page_style.size.width, Some(Length::from(relative(1.))));
        assert_eq!(page_style.min_size.width, Some(Length::from(px(0.))));

        let mut collapsible = crate::refinement::collapsible_body_container();
        let collapsible_style = collapsible.style();
        assert_eq!(collapsible_style.display, Some(Display::Flex));
        assert_eq!(
            collapsible_style.flex_direction,
            Some(FlexDirection::Column)
        );
        assert_eq!(
            collapsible_style.size.width,
            Some(Length::from(relative(1.)))
        );
        assert_eq!(collapsible_style.min_size.width, Some(Length::from(px(0.))));
    }
}

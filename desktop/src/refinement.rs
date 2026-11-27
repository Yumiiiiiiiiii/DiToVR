//! 通知・オーバーレイ設定画面、共通の数値グリッド、折りたたみセクション、および変更時だけ表示する保存欄。
//! 試聴は編集中の設定、通知テストはCoreに保存した設定を使用する。
use super::*;
use crate::settings::CollapsibleSection;
use ditovr_core::config::schema::{self, SettingGroup, SettingKey};

/// 2 列レイアウトから 1 列へ折り返すビューポート幅（既定 760px・最小 620px では常に 2 列）。
const COMPACT_STACK_WIDTH: f32 = 560.;

impl Workspace {
    pub(super) fn dirty_badge(&self) -> AnyElement {
        let p = self.p();
        h_flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(5.))
            .px(px(8.))
            .py(px(2.))
            .rounded_full()
            .bg(Hsla::from(rgb(p.blue)).opacity(if self.dark { 0.22 } else { 0.14 }))
            .border_1()
            .border_color(Hsla::from(rgb(p.blue)).opacity(0.45))
            .child(div().size(px(5.)).rounded_full().bg(rgb(p.blue)))
            .child(
                div()
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(p.blue))
                    .child("変更あり"),
            )
            .into_any_element()
    }

    pub(super) fn collapsible_section(
        &self,
        section: CollapsibleSection,
        number: Option<&str>,
        title: &str,
        description: &str,
        body: impl FnOnce(&Self, &mut Context<Self>) -> AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.p();
        let now = Instant::now();
        let progress = self.section_motions[section as usize].value(now);
        let active = self.section_motions[section as usize].active(now);
        let show_badge = self
            .sections
            .shows_dirty_badge(section, self.section_dirty(section, cx));

        let heading: AnyElement = if let Some(num) = number {
            h_flex()
                .w_full()
                .min_w_0()
                .gap_3()
                .items_baseline()
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(rgb(p.blue))
                        .child(num.to_owned()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(18.))
                        .line_height(px(28.8))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.to_owned()),
                )
                .into_any_element()
        } else {
            div()
                .w_full()
                .min_w_0()
                .text_size(px(14.))
                .line_height(px(22.))
                .font_weight(FontWeight::MEDIUM)
                .child(title.to_owned())
                .into_any_element()
        };

        v_flex()
            .w_full()
            .min_w_0()
            .child(
                div()
                    .id(("collapsible-section", section as usize))
                    .w_full()
                    .min_w_0()
                    .px(px(6.))
                    .py(px(if number.is_some() { 6. } else { 10. }))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(Hsla::from(rgb(p.hover)).opacity(0.35)))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_section(section, cx);
                    }))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(if number.is_some() { 4. } else { 2. }))
                            .child(heading)
                            .when(!description.is_empty(), |e| {
                                e.child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .child(self.note(description.to_owned())),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .when(show_badge, |e| e.child(self.dirty_badge()))
                            .child(
                                Icon::new(IconName::ChevronRight)
                                    .size(px(14.))
                                    .text_color(rgb(p.muted))
                                    .rotate(radians(progress * std::f32::consts::FRAC_PI_2)),
                            ),
                    ),
            )
            .when(progress > 0. || active, |e| {
                let inner = collapsible_body_container()
                    .opacity(progress)
                    .child(body(self, cx))
                    .into_any_element();
                e.child(self.reveal(
                    inner,
                    progress,
                    self.section_heights[section as usize].clone(),
                ))
            })
            .into_any_element()
    }

    pub(super) fn compact_number_field(
        &self,
        key: SettingKey,
        index: usize,
        is_overlay: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let input = if is_overlay {
            self.overlay_numbers.get(index)?
        } else {
            self.runtime_numbers.get(index)?
        };
        let p = self.p();
        let spec = schema::spec(key);
        let number = key.number_spec();
        let dec_id = if is_overlay {
            ("overlay-dec", index)
        } else {
            ("runtime-dec", index)
        };
        let inc_id = if is_overlay {
            ("overlay-inc", index)
        } else {
            ("runtime-inc", index)
        };

        Some(
            field_column()
                .gap(px(4.))
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .justify_between()
                        .items_baseline()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_weight(FontWeight::MEDIUM)
                                .child(spec.label),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.))
                                .text_color(rgb(p.muted))
                                .child(number.format_range()),
                        ),
                )
                .child(
                    field_description_container()
                        .text_color(rgb(p.muted))
                        .child(spec.description),
                )
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            Button::new(dec_id)
                                .small()
                                .w(px(30.))
                                .flex_shrink_0()
                                .px_0()
                                .label("−")
                                .disabled(self.runtime_busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if is_overlay {
                                        this.step_overlay_number(index, -1, window, cx);
                                    } else {
                                        this.step_runtime_number(index, -1, window, cx);
                                    }
                                })),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(input).w_full()),
                        )
                        .child(
                            Button::new(inc_id)
                                .small()
                                .w(px(30.))
                                .flex_shrink_0()
                                .px_0()
                                .label("+")
                                .disabled(self.runtime_busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if is_overlay {
                                        this.step_overlay_number(index, 1, window, cx);
                                    } else {
                                        this.step_runtime_number(index, 1, window, cx);
                                    }
                                })),
                        )
                        .child(
                            div()
                                .w(px(30.))
                                .flex_shrink_0()
                                .text_size(px(12.))
                                .text_color(rgb(p.muted))
                                .child(number.unit),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn compact_number_grid(
        &self,
        window: &Window,
        items: &[(SettingKey, usize, bool)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let stacked = window.viewport_size().width < px(COMPACT_STACK_WIDTH);
        let rows: Vec<AnyElement> = if stacked {
            items
                .iter()
                .filter_map(|&(key, index, is_overlay)| {
                    self.compact_number_field(key, index, is_overlay, cx)
                })
                .collect()
        } else {
            items
                .chunks(2)
                .filter_map(|pair| {
                    let mut cells: Vec<AnyElement> = pair
                        .iter()
                        .filter_map(|&(key, index, is_overlay)| {
                            self.compact_number_field(key, index, is_overlay, cx)
                        })
                        .collect();
                    if cells.is_empty() {
                        return None;
                    }
                    if cells.len() == 1 {
                        cells.push(div().flex_1().min_w_0().into_any_element());
                    }
                    Some(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_start()
                            .gap(px(20.))
                            .children(cells)
                            .into_any_element(),
                    )
                })
                .collect()
        };
        v_flex()
            .w_full()
            .min_w_0()
            .gap(px(14.))
            .children(rows)
            .into_any_element()
    }

    pub(super) fn refined_home(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_runtime_numbers(window, cx);
        let p = self.p();
        let stacked = window.viewport_size().width < px(COMPACT_STACK_WIDTH);
        let notification_group = SettingGroup::Notification;
        let sound_group = SettingGroup::SoundAndDisplay;
        let sound_only_spec = schema::spec(SettingKey::NotificationSoundOnly);
        let receive_spec = schema::spec(SettingKey::ReceiveMode);

        v_flex()
            .w_full()
            .min_w_0()
            .gap(px(16.))
            .child(self.heading("通知の設定"))
            .child(self.collapsible_section(
                CollapsibleSection::NotificationCore,
                Some("01"),
                notification_group.label(),
                notification_group.description(),
                |this, cx| {
                    let timeout_cell =
                        this.compact_number_field(SettingKey::NotificationTimeout, 0, false, cx);
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap(px(14.))
                        .child(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(sound_only_spec.label),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .child(this.note(sound_only_spec.description)),
                                )
                                .child(this.modes(cx)),
                        )
                        .child(
                            div()
                                .flex()
                                .w_full()
                                .min_w_0()
                                .gap(px(20.))
                                .when(stacked, |e| e.flex_col())
                                .when(!stacked, |e| e.items_start())
                                .child(
                                    field_column()
                                        .gap(px(4.))
                                        .child(
                                            div()
                                                .w_full()
                                                .min_w_0()
                                                .font_weight(FontWeight::MEDIUM)
                                                .child(receive_spec.label),
                                        )
                                        .child(
                                            field_description_container()
                                                .text_color(rgb(p.muted))
                                                .child(receive_spec.description),
                                        )
                                        .child(Select::new(&this.receive).w_full())
                                        .when(this.receive.read(cx).selected != 0, |e| {
                                            e.child(
                                                div()
                                                    .w_full()
                                                    .min_w_0()
                                                    .child(this.note("一覧は「接続」で編集")),
                                            )
                                        }),
                                )
                                .child(match timeout_cell {
                                    Some(field) => field,
                                    None if !stacked => div().flex_1().min_w_0().into_any_element(),
                                    None => div().into_any_element(),
                                }),
                        )
                        .into_any_element()
                },
                cx,
            ))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(10.))
                    .pt(px(14.))
                    .border_t_1()
                    .border_color(rgb(p.line))
                    .child(self.collapsible_section(
                        CollapsibleSection::SoundCore,
                        Some("02"),
                        sound_group.label(),
                        sound_group.description(),
                        |this, cx| this.refined_audio(window, cx),
                        cx,
                    ))
                    .when(!self.runtime_numbers.is_empty(), |e| {
                        e.child(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .pt(px(8.))
                                .border_t_1()
                                .border_color(rgb(p.line))
                                .child(self.collapsible_section(
                                    CollapsibleSection::TextLimits,
                                    None,
                                    "文字数の上限",
                                    "タイトルと本文の表示文字数の上限を設定します。",
                                    |this, cx| {
                                        this.compact_number_grid(
                                            window,
                                            &[
                                                (SettingKey::MaxTitleLength, 1, false),
                                                (SettingKey::MaxContentLength, 2, false),
                                            ],
                                            cx,
                                        )
                                    },
                                    cx,
                                )),
                        )
                    }),
            )
            .into_any_element()
    }

    pub(super) fn refined_overlay_page(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_overlay_numbers(window, cx);
        let p = self.p();
        let stacked = window.viewport_size().width < px(COMPACT_STACK_WIDTH);
        let group = SettingGroup::Overlay;
        let mode_spec = schema::spec(SettingKey::OverlayMode);
        let mode_selected = self.overlay_mode.read(cx).selected;
        let mode_detail = settings::overlay_mode_options()
            .get(mode_selected)
            .map(|o| format!("{}：{}", o.label, o.description))
            .unwrap_or_default();
        let anchor_spec = schema::spec(SettingKey::OverlayAnchor);
        let anchor_selected = self.overlay_anchor.read(cx).selected;
        let anchor_detail = settings::overlay_anchor_options()
            .get(anchor_selected)
            .map(|o| format!("{}：{}", o.label, o.description))
            .unwrap_or_default();

        let placement_items: Vec<(SettingKey, usize, bool)> = SettingKey::OVERLAY_PLACEMENT_NUMBERS
            .into_iter()
            .enumerate()
            .map(|(index, key)| (key, index, true))
            .collect();

        v_flex()
            .w_full()
            .min_w_0()
            .gap(px(16.))
            .child(self.heading("オーバーレイの設定"))
            .child(self.collapsible_section(
                CollapsibleSection::OverlayCore,
                Some("01"),
                group.label(),
                group.description(),
                |this, _cx| {
                    div()
                        .flex()
                        .w_full()
                        .min_w_0()
                        .gap(px(20.))
                        .when(stacked, |e| e.flex_col())
                        .when(!stacked, |e| e.items_start())
                        .child(
                            field_column()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(mode_spec.label),
                                )
                                .child(
                                    field_description_container()
                                        .text_color(rgb(p.muted))
                                        .child(mode_spec.description),
                                )
                                .child(Select::new(&this.overlay_mode).w_full())
                                .when(!mode_detail.is_empty(), |e| {
                                    e.child(div().w_full().min_w_0().child(this.note(mode_detail)))
                                }),
                        )
                        .child(
                            field_column()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(anchor_spec.label),
                                )
                                .child(
                                    field_description_container()
                                        .text_color(rgb(p.muted))
                                        .child(anchor_spec.description),
                                )
                                .child(Select::new(&this.overlay_anchor).w_full())
                                .when(!anchor_detail.is_empty(), |e| {
                                    e.child(
                                        div().w_full().min_w_0().child(this.note(anchor_detail)),
                                    )
                                }),
                        )
                        .into_any_element()
                },
                cx,
            ))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .pt(px(10.))
                    .border_t_1()
                    .border_color(rgb(p.line))
                    .child(self.collapsible_section(
                        CollapsibleSection::OverlayDetails,
                        None,
                        "配置の詳細",
                        "位置（X / Y / Z）・距離・幅・拡大率・回転・透明度を細かく調整します。",
                        |this, cx| this.compact_number_grid(window, &placement_items, cx),
                        cx,
                    )),
            )
            .into_any_element()
    }

    fn refined_audio(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.p();
        let stacked = window.viewport_size().width < px(COMPACT_STACK_WIDTH);
        let sound_spec = schema::spec(SettingKey::NotificationSound);
        let volume_spec = schema::spec(SettingKey::NotificationVolume);
        let volume_number = SettingKey::NotificationVolume.number_spec();
        let file_name = self
            .file
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "ファイルは未選択".into());
        let external = self.runtime_view.as_ref().is_some_and(|v| !v.preview);
        let volume_measure = self.volume_width.clone();
        let volume_view = cx.entity().downgrade();

        div()
            .flex()
            .w_full()
            .min_w_0()
            .gap(px(20.))
            .when(stacked, |e| e.flex_col())
            .when(!stacked, |e| e.items_start())
            .child(
                field_column()
                    .gap(px(4.))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .font_weight(FontWeight::MEDIUM)
                            .child(sound_spec.label),
                    )
                    .child(
                        field_description_container()
                            .text_color(rgb(p.muted))
                            .child(sound_spec.description),
                    )
                    .child(Select::new(&self.source).disabled(self.playing).w_full())
                    .when(
                        self.file_motion.value(Instant::now()) > 0.
                            || self.file_motion.active(Instant::now()),
                        |e| {
                            e.child(
                                self.reveal(
                                    v_flex()
                                        .w_full()
                                        .min_w_0()
                                        .pt_2()
                                        .pb_1()
                                        .gap_2()
                                        .child(
                                            field_description_container()
                                                .text_color(rgb(p.muted))
                                                .child(file_name),
                                        )
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .min_w_0()
                                                .gap_3()
                                                .flex_wrap()
                                                .child(
                                                    Button::new("pick")
                                                        .small()
                                                        .icon(
                                                            Icon::empty()
                                                                .path("ditovr/file-audio.svg"),
                                                        )
                                                        .label(if self.picking {
                                                            "選択中…"
                                                        } else {
                                                            "ファイルを選ぶ"
                                                        })
                                                        .disabled(
                                                            self.picking
                                                                || self.playing
                                                                || self.sound != Sound::File,
                                                        )
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.pick_file(cx)
                                                        })),
                                                )
                                                .child(self.note("MP3 / WAV / Ogg · 16 MiBまで")),
                                        )
                                        .into_any_element(),
                                    self.file_motion.value(Instant::now()),
                                    self.file_height.clone(),
                                ),
                            )
                        },
                    ),
            )
            .child(
                field_column()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .justify_between()
                            .items_baseline()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(volume_spec.label),
                            )
                            .child(
                                div().flex_shrink_0().text_color(rgb(p.blue)).child(format!(
                                    "{:.0}{}",
                                    self.volume_value, volume_number.unit
                                )),
                            ),
                    )
                    .child(
                        volume_slider_container()
                            .id("volume-keyboard")
                            .track_focus(&self.volume_focus.clone().tab_index(0).tab_stop(true))
                            .on_key_down(cx.listener(move |this, e: &KeyDownEvent, _, cx| {
                                let min = volume_number.min as f32;
                                let max = volume_number.max as f32;
                                let value = match e.keystroke.key.as_str() {
                                    "left" | "down" => this.volume_value - 1.,
                                    "right" | "up" => this.volume_value + 1.,
                                    "home" => min,
                                    "end" => max,
                                    _ => return,
                                }
                                .clamp(min, max);
                                this.volume_value = value;
                                this.volume_motion.set(value, Instant::now(), this.reduced);
                                cx.notify();
                                cx.stop_propagation();
                            }))
                            // gpui-component 0.5.1 の Slider は prepaint の canvas で bounds を
                            // 更新しても cx.notify() を呼ばないため、初回描画や 640px への縮小直後に
                            // 旧幅の bar_size が残って塗りが消える。幅変化時だけ次フレームで 1 回再描画する。
                            .child(
                                canvas(
                                    |_, _, _| (),
                                    move |bounds, _, window, _| {
                                        let width: f32 = bounds.size.width.into();
                                        if (volume_measure.replace(width) - width).abs() > 0.1 {
                                            let view = volume_view.clone();
                                            window.on_next_frame(move |_, cx| {
                                                let _ = view.update(cx, |_, cx| cx.notify());
                                            });
                                        }
                                    },
                                )
                                .absolute()
                                .inset_0(),
                            )
                            // 未塗りトラックは bar_color.opacity(0.2) でダーク背景に沈みやすいため、
                            // 同じ高さ（h_1p5）のレールを背面に置いて 0% や狭い幅でもトラック線が見えるようにする。
                            .child(
                                volume_slider_track_backdrop()
                                    .child(div().w_full().h_1p5().rounded_full().bg(rgb(p.line))),
                            )
                            .child(Slider::new(&self.volume).horizontal())
                            .when(self.volume_focus.is_focused(window), |e| {
                                e.child(
                                    div()
                                        .absolute()
                                        .inset(px(-4.))
                                        .border_2()
                                        .border_color(rgb(p.blue))
                                        .rounded(px(8.)),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .justify_end()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Button::new("listen")
                                    .ghost()
                                    .small()
                                    .icon(Icon::empty().path("ditovr/play.svg"))
                                    .label("音を試聴")
                                    .disabled(self.playing || self.runtime_busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.test(true, cx))),
                            )
                            .child(
                                Button::new("test")
                                    .small()
                                    .icon(IconName::Bell)
                                    .label("通知を試す")
                                    .disabled(self.playing || self.runtime_busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.test(false, cx))),
                            ),
                    )
                    .child(div().w_full().min_w_0().child(self.note(if external {
                        "試聴は編集中の設定、通知テストは保存した設定を使います。"
                    } else {
                        "試聴は最大4秒。デモでは外部に通知を送りません。"
                    }))),
            )
            .into_any_element()
    }

    pub(super) fn refined_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.p();
        let progress = self.footer_motion.value(Instant::now()).clamp(0., 1.);
        // 高さは一度だけ確保し、中身だけを動かしてスクロール領域の再計算を避ける。
        let offset = if self.reduced {
            0.
        } else {
            8. * (1. - progress)
        };
        div()
            .flex_shrink_0()
            .h(px(72.))
            .overflow_hidden()
            .child(
                h_flex()
                    .relative()
                    .top(px(offset))
                    .h(px(72.))
                    .w_full()
                    .justify_between()
                    .gap_4()
                    .px_7()
                    .border_t_1()
                    .border_color(rgb(p.line))
                    .bg(rgb(p.canvas))
                    .opacity(progress)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .text_color(rgb(p.muted))
                            .child(
                                v_flex().gap(px(2.)).child(
                                    h_flex()
                                        .gap_2()
                                        .child(div().size(px(5.)).rounded_full().bg(rgb(p.blue)))
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(p.text))
                                                .child(if self.runtime_saving {
                                                    "保存しています…"
                                                } else {
                                                    "未保存の変更"
                                                }),
                                        ),
                                ),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_shrink_0()
                            .child(
                                Button::new("discard-draft")
                                    .label("取り消す")
                                    .disabled(self.runtime_busy || !self.footer_dirty)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.discard_draft(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("save-runtime")
                                    .primary()
                                    .label("保存")
                                    .disabled(self.runtime_busy || !self.footer_dirty)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.runtime.is_some() {
                                            this.runtime_action("save", cx);
                                        } else {
                                            this.commit_draft(cx);
                                            this.feedback(
                                                "変更を反映しました（この起動中のみ）。",
                                                false,
                                                cx,
                                            );
                                        }
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn refined_notice(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.p();
        h_flex()
            .w_full()
            .min_w_0()
            .pt_2()
            .gap_3()
            .opacity(self.feedback_motion.value(Instant::now()))
            .child(
                notice_message_container()
                    .text_size(px(12.))
                    .line_height(px(20.))
                    .text_color(rgb(if self.error {
                        if self.dark { 0xffb4ab } else { 0xaa3026 }
                    } else {
                        p.muted
                    }))
                    .child(self.message.clone()),
            )
            .child(
                Button::new("dismiss-notice")
                    .ghost()
                    .small()
                    .label("閉じる")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.notice = false;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}

pub(super) fn field_column() -> Div {
    v_flex().flex_1().min_w_0()
}

pub(super) fn field_description_container() -> Div {
    div()
        .w_full()
        .min_w_0()
        .text_size(px(12.))
        .line_height(px(18.))
}

pub(super) fn collapsible_body_container() -> Div {
    v_flex().w_full().min_w_0().pt(px(10.))
}

pub(super) fn volume_slider_container() -> Div {
    h_flex().w_full().min_w_0().relative().items_center()
}

pub(super) fn volume_slider_track_backdrop() -> Div {
    div().absolute().inset_0().flex().items_center()
}

pub(super) fn notice_message_container() -> Div {
    div().flex_1().min_w_0()
}

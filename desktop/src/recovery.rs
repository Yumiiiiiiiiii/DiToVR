//! デスクトップ設定で XSOverlay 自動復旧を表示・操作する。
use super::*;
use ditovr_core::config::schema::{self, SettingKey};
use ditovr_core::vr::supervisor::RecoveryState;

struct RecoveryNumber {
    label: &'static str,
    min: u32,
    max: u32,
    unit: &'static str,
}

impl RecoveryNumber {
    const fn from_schema(key: SettingKey) -> Self {
        let spec = schema::spec(key);
        let number = key.number_spec();
        Self {
            label: spec.label,
            min: number.min as u32,
            max: number.max as u32,
            unit: number.unit,
        }
    }
}

const DELAY: RecoveryNumber = RecoveryNumber::from_schema(SettingKey::XsOverlayRecoveryDelaySecs);
const MAX_RESTARTS: RecoveryNumber =
    RecoveryNumber::from_schema(SettingKey::XsOverlayRecoveryMaxRestarts);

impl RecoveryNumber {
    fn parse(&self, value: &str) -> Result<u32, String> {
        value
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (self.min..=self.max).contains(n))
            .ok_or_else(|| {
                format!(
                    "{}は {}〜{}{} の整数を入力してください。",
                    self.label, self.min, self.max, self.unit
                )
            })
    }
}

impl Workspace {
    pub(super) fn recovery_limits(&self, cx: &App) -> Result<(u32, u32), String> {
        let [_timeout, _max_title, _max_content, delay, max_restarts] =
            self.runtime_numbers.as_slice()
        else {
            return Err("自動復旧の設定を読み込めませんでした。".into());
        };
        Ok((
            DELAY.parse(&delay.read(cx).value())?,
            MAX_RESTARTS.parse(&max_restarts.read(cx).value())?,
        ))
    }

    pub(super) fn recovery_core_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let recovery_spec = schema::spec(SettingKey::XsOverlayRecovery);
        self.row(
            recovery_spec.label,
            recovery_spec.description,
            self.recovery_toggle(Toggle::Recovery, self.recovery_enabled, cx),
        )
    }

    pub(super) fn recovery_details_body(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(view) = &self.runtime_view else {
            return div().into_any_element();
        };
        let status = view.recovery_status;
        let resume = matches!(
            status.state,
            RecoveryState::Paused | RecoveryState::Exhausted
        );
        let next_attempt = status
            .next_attempt_in
            .map(|wait| {
                format!(
                    "{} 秒",
                    wait.as_secs() + u64::from(wait.subsec_nanos() != 0)
                )
            })
            .unwrap_or_else(|| "—".into());
        if self.runtime_numbers.len() < 5 {
            return div().into_any_element();
        }

        let steamvr_only_spec = schema::spec(SettingKey::XsOverlayRecoveryOnlyWhileSteamVr);
        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .pb_4()
            .child(self.row(
                steamvr_only_spec.label,
                steamvr_only_spec.description,
                self.recovery_toggle(
                    Toggle::RecoverySteamVrOnly,
                    self.recovery_steamvr_only,
                    cx,
                ),
            ))
            .child(self.compact_number_grid(
                window,
                &[
                    (SettingKey::XsOverlayRecoveryDelaySecs, 3, false),
                    (SettingKey::XsOverlayRecoveryMaxRestarts, 4, false),
                ],
                cx,
            ))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .child(format!("現在の状態  {}", state_label(status.state))),
                    )
                    .child(div().w_full().min_w_0().child(self.note(format!(
                        "再起動 {} 回 / 次回試行まで {}",
                        status.restarts, next_attempt
                    ))))
                    .when(status.state == RecoveryState::Exhausted, |e| {
                        e.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .child(self.note("「再開」で試行回数をリセットできます。")),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("recovery-pause-resume")
                            .label(if resume { "再開" } else { "一時停止" })
                            .disabled(self.runtime_busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.recovery_action(false, cx);
                            })),
                    )
                    .child(
                        Button::new("recovery-restart")
                            .label("手動再起動")
                            .disabled(self.runtime_busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.recovery_action(true, cx);
                            })),
                    ),
            )
            .child(div().w_full().min_w_0().child(self.note(
                "手動終了と異常終了は区別できないため、意図して閉じたい場合は一時停止してください。",
            )))
            .into_any_element()
    }

    fn recovery_toggle(
        &self,
        toggle: Toggle,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .gap_2()
            .child(self.note(if enabled { "ON" } else { "OFF" }))
            .child(self.toggle(toggle, cx))
    }

    fn recovery_action(&mut self, restart: bool, cx: &mut Context<Self>) {
        let Some(view) = &self.runtime_view else {
            return;
        };
        let state = view.recovery_status.state;
        let blocked = if !view.recovery_policy.enabled {
            Some("XSOverlay 自動復旧を ON にして保存してください。")
        } else if view.preview {
            Some("プレビューでは自動復旧を操作できません。")
        } else if !view.running {
            Some("接続画面で通知受信を開始してください。")
        } else if state == RecoveryState::Disabled {
            Some("この起動モードでは XSOverlay 自動復旧を操作できません。")
        } else if restart {
            restart_blocked(state)
        } else {
            None
        };
        if let Some(message) = blocked {
            self.feedback(message, true, cx);
            return;
        }
        let action = if restart {
            "restart_xsoverlay"
        } else if matches!(state, RecoveryState::Paused | RecoveryState::Exhausted) {
            "resume_recovery"
        } else {
            "pause_recovery"
        };
        self.runtime_action(action, cx);
    }
}

fn state_label(state: RecoveryState) -> &'static str {
    match state {
        RecoveryState::Disabled => "無効",
        RecoveryState::Idle => "待機中",
        RecoveryState::Watching => "監視中",
        RecoveryState::Starting => "起動中",
        RecoveryState::Backoff => "再試行待ち",
        RecoveryState::Exhausted => "再起動回数の上限に到達",
        RecoveryState::Paused => "一時停止中",
        RecoveryState::WaitingSteamVr => "SteamVR の起動待ち",
    }
}

fn restart_blocked(state: RecoveryState) -> Option<&'static str> {
    match state {
        RecoveryState::Paused => Some("自動復旧の一時停止中です。先に再開してください。"),
        RecoveryState::Starting => Some("XSOverlay を起動中です。完了をお待ちください。"),
        RecoveryState::Watching => Some("XSOverlay は起動済みです。"),
        RecoveryState::WaitingSteamVr => Some("SteamVR の起動をお待ちください。"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{DELAY, MAX_RESTARTS, RecoveryState, restart_blocked};

    #[test]
    fn recovery_limits_reject_invalid_drafts_and_accept_inclusive_bounds() {
        for (field, valid, invalid) in [
            (&DELAY, ["5", "120"], ["4", "121"]),
            (&MAX_RESTARTS, ["1", "10"], ["0", "11"]),
        ] {
            for value in valid {
                assert_eq!(field.parse(value), Ok(value.parse::<u32>().unwrap()));
            }
            for value in invalid.into_iter().chain(["", "1.5", "-5", "4294967296"]) {
                assert!(field.parse(value).unwrap_err().contains(field.label));
            }
        }
    }

    #[test]
    fn manual_restart_is_available_after_the_limit_but_blocked_while_paused() {
        assert!(restart_blocked(RecoveryState::Exhausted).is_none());
        assert!(restart_blocked(RecoveryState::Paused).is_some());
    }
}

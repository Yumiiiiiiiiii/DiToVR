//! 更新の設定表示と初回案内。更新処理本体は update.rs、接続処理は runtime.rs が担当する。
use super::*;
use crate::update::{Host, Phase, UpdateGate, Updater};
use std::sync::{Arc, atomic::AtomicBool};

/// 更新の適用を、設定の編集と排他的に予約し、受信を止める。
pub(super) struct UpdateHost {
    pub runtime: crate::runtime::Runtime,
    pub gate: Arc<UpdateGate>,
    /// 更新のために受信を止めたとき、止める前に動いていたか。ユーザーが止めていた受信は再開しない。
    was_running: AtomicBool,
    tray: std::sync::Weak<std::sync::Mutex<Option<crate::shell::TraySession>>>,
}
impl UpdateHost {
    fn new(runtime: crate::runtime::Runtime, workspace: &Workspace) -> Self {
        Self {
            runtime,
            gate: workspace.update_gate.clone(),
            was_running: AtomicBool::new(false),
            tray: Arc::downgrade(&workspace.runtime_tray),
        }
    }
}
impl Host for UpdateHost {
    fn prepare(&self) -> Result<bool, &'static str> {
        use std::sync::atomic::Ordering::SeqCst;
        // 編集中でなければ適用を予約する。以降の編集の公開は予約を壊せない（UpdateGate）。
        if !self.gate.try_reserve() {
            return Ok(false);
        }
        // 稼働の判定と停止を1回のロックで行う。設定を読めない状態でも止めるものが無いだけで、更新は進める。
        let paused = self.runtime.pause_for_update();
        self.was_running.store(paused.was_running, SeqCst);
        if !paused.overlay_stopped {
            return Err("OpenVR の停止を確認できなかったため、更新を中止しました。");
        }
        Ok(true)
    }
    fn commit(&self) -> bool {
        // 画面（UIスレッド）が最新の編集状態を見て確定する。最大3秒待つ。
        self.gate.commit(std::time::Duration::from_secs(3))
    }
    fn cancel(&self) -> bool {
        // 予約は先に解放する。再開は音声の準備などで数秒かかり得て、その間も「適用中」と表示し続けないため。
        // 更新前に動いていた場合だけ再開し、結果を返す。
        let was_running = self
            .was_running
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        self.gate.release();
        !was_running || self.runtime.resume_for_update().is_ok()
    }

    fn cleanup_before_exit(&self) {
        if let Some(tray) = self.tray.upgrade() {
            let session = tray.lock().unwrap_or_else(|e| e.into_inner()).take();
            drop(session);
        }
    }
}

fn phase_text(phase: Phase, version: Option<&str>, downloaded: u64, total: Option<u64>) -> String {
    let version = version.unwrap_or("");
    match phase {
        Phase::Idle => "確認していません。".into(),
        Phase::Checking => "更新を確認しています…".into(),
        Phase::Current => "最新の版です。".into(),
        Phase::Available => format!("新しい版 {version} があります。"),
        Phase::Downloading => match total {
            Some(total) if total > 0 => format!(
                "{version} をダウンロード中 ({}%)",
                downloaded.min(total) * 100 / total
            ),
            _ => format!("{version} をダウンロード中…"),
        },
        Phase::Waiting => format!("{version} を適用できるまで待機しています。"),
        Phase::Installing => format!("{version} を適用しています。"),
        Phase::Error => "更新に失敗しました。".into(),
    }
}

/// 上部通知に出すのは、適用の段階（待機・適用中）で失敗したときだけ。受信を止めたまま失敗し得る場面で、
/// 画面のほかの場所からは気づきにくい。オフラインなどによる確認・ダウンロードの失敗は、設定画面の表示だけにする。
/// 失敗の回数で判定するため、画面が途中の状態（トレイ格納中など）を取りこぼしても、未表示の失敗を一度だけ通知できる。
fn unseen_apply_failure(failures: u32, seen: u32) -> bool {
    failures > seen
}

impl Workspace {
    /// 更新の状態が変わったか。変わっていたら記録して true。
    pub(super) fn refresh_update_status(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(updater) = &self.updater else {
            return false;
        };
        let s = updater.snapshot();
        // 状態の差分判定より前に確認する。差分が同じでも、未表示の適用失敗は一度だけ通知する。
        if !s.store_managed && unseen_apply_failure(s.apply_failures, self.update_failures_seen) {
            self.update_failures_seen = s.apply_failures;
            if let Some(message) = s.message.clone() {
                self.feedback(message, true, cx);
            }
        }
        let key = (
            s.phase,
            s.downloaded,
            s.auto_update,
            s.message.clone(),
            s.version.clone(),
        );
        if self.update_key.as_ref() == Some(&key) {
            return false;
        }
        self.update_key = Some(key);
        true
    }

    pub(super) fn init_updater(
        &mut self,
        runtime: &crate::runtime::Runtime,
        cx: &mut Context<Self>,
    ) {
        let options = crate::runtime::OPTIONS.get().cloned().unwrap_or_default();
        let (directory, sources) = match std::env::var_os("APPDATA") {
            Some(appdata) if !options.preview => {
                let appdata = PathBuf::from(appdata);
                let sources = [
                    appdata
                        .join(crate::paths::PREVIOUS_CONFIG_DIRECTORY)
                        .join("updates.json"),
                    appdata
                        .join(crate::paths::TAURI_IDENTIFIER)
                        .join("updates.json"),
                ];
                (
                    appdata.join(crate::paths::CONFIG_DIRECTORY),
                    sources.to_vec(),
                )
            }
            _ => (
                std::env::temp_dir().join("ditovr-preview-no-writes"),
                vec![],
            ),
        };
        let path = directory.join("updates.json");
        // 旧保存先の設定は、Updater が読む前に移行する（読込後だと今回の起動に反映されない）。
        let migration_failed = !options.preview && !crate::update::store_managed() && {
            let refs: Vec<&std::path::Path> = sources.iter().map(|p| p.as_path()).collect();
            crate::update::migrate_preferences_from(&refs, &path).is_err()
        };
        let updater = match Updater::new(path, options.preview, options.debug) {
            Ok(updater) => updater,
            Err(message) => {
                self.feedback(message, true, cx);
                return;
            }
        };
        if migration_failed {
            updater.report_migration_failure();
        }
        updater.start(Arc::new(UpdateHost::new(runtime.clone(), self)));
        self.updater = Some(updater);
    }

    /// 動作設定ページの更新欄。Store版は更新をStoreに任せる旨だけ表示する。
    pub(super) fn update_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(updater) = self.updater.clone() else {
            return div().into_any_element();
        };
        let s = updater.snapshot();
        if s.store_managed {
            return self.row(
                "更新",
                "更新は Microsoft Store が管理します。Microsoft Store の「ライブラリ」で確認できます。",
                self.note(format!("v{}", s.current_version)),
            );
        }
        let detail = match (&s.message, &s.disabled_reason) {
            (Some(message), _) => message.clone(),
            (None, Some(reason)) if s.phase == Phase::Idle => reason.clone(),
            _ => phase_text(s.phase, s.version.as_deref(), s.downloaded, s.total),
        };
        let busy = matches!(
            s.phase,
            Phase::Checking | Phase::Downloading | Phase::Waiting | Phase::Installing
        );
        let toggle_updater = updater.clone();
        let check_updater = updater;
        let auto = s.auto_update;
        let Some(runtime) = self.runtime.clone() else {
            return div().into_any_element();
        };
        let host = Arc::new(UpdateHost::new(runtime, self));
        self.row(
            "自動アップデート",
            &format!("v{} · {detail}", s.current_version),
            h_flex()
                .gap_2()
                .flex_wrap()
                .justify_end()
                .child(
                    Button::new("update-check")
                        .label("今すぐ確認")
                        .disabled(busy || !s.can_check)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.update_gate.is_committed() {
                                return;
                            }
                            check_updater.check_now(host.clone());
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("update-auto")
                        .label(if auto {
                            "自動: オン"
                        } else {
                            "自動: オフ"
                        })
                        .disabled(s.phase == Phase::Installing)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.update_gate.is_committed() {
                                return;
                            }
                            if let Err(message) = toggle_updater.set_auto_update(!auto) {
                                this.feedback(message, true, cx);
                            }
                            cx.notify();
                        })),
                ),
        )
    }

    /// 初回案内。設定が未完了のときだけ通知画面の上に出す。
    pub(super) fn onboarding_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.p();
        v_flex()
            .w_full()
            .min_w_0()
            .mt_3()
            .gap_2()
            .p_4()
            .rounded(px(10.))
            .border_1()
            .border_color(rgb(p.blue))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("最初の接続を整えましょう"),
            )
            .child(div().w_full().min_w_0().child(self.note(
                "Discord の開発者ポータルでアプリを作り、「接続」でクライアント ID と Secret を入力すると VR に通知が届きます。通知の本文や認証情報は外部へ送りません。",
            )))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("onboarding-portal")
                            .label("開発者ポータルを開く")
                            .on_click(|_, _, _| {
                                crate::shell::open_url("https://discord.com/developers/applications")
                            }),
                    )
                    .child(
                        Button::new("onboarding-connect")
                            .primary()
                            .label("接続設定を開く")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.finish_onboarding(cx);
                                this.go_to_page(PAGE_CONNECTIONS, cx);
                            })),
                    )
                    .child(
                        Button::new("onboarding-later")
                            .ghost()
                            .label("あとで")
                            .on_click(cx.listener(|this, _, _, cx| this.finish_onboarding(cx))),
                    ),
            )
            .into_any_element()
    }

    /// Runtime::execute は状態ロックを待つため、UIスレッドでは呼ばず背景で実行して結果だけ反映する。
    pub(super) fn finish_onboarding(&mut self, cx: &mut Context<Self>) {
        let Some(runtime) = self.runtime.clone() else {
            cx.notify();
            return;
        };
        // ほかの操作の実行中は受け付けない（runtime_action と同じ）。保存が終わるまでは処理中として、
        // 自動更新が保存の途中で確定してプロセスが終了しないようにする。
        if self.runtime_busy || self.update_gate.is_committed() {
            return;
        }
        self.runtime_busy = true;
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { runtime.execute("onboarding", Default::default()) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.runtime_busy = false;
                match result {
                    Ok(view) => {
                        this.update_runtime_status(&view);
                        cx.notify();
                    }
                    // 保存できなかったときは案内が残る理由を示す（従来は黙って閉じられなかった）。
                    Err(message) => this.feedback(message, true, cx),
                }
            });
        })
        .detach();
    }

    pub(super) fn go_to_page(&mut self, page: usize, cx: &mut Context<Self>) {
        if self.page == page {
            return;
        }
        let now = Instant::now();
        self.page = page;
        self.scroll.set_offset(point(px(0.), px(0.)));
        self.nav_motion.set(page as f32, now, self.reduced);
        self.overlay_mode.update(cx, |s, cx| s.close(cx));
        self.overlay_anchor.update(cx, |s, cx| s.close(cx));
        self.receive.update(cx, |s, cx| s.close(cx));
        self.source.update(cx, |s, cx| s.close(cx));
        self.panel.select(page, now, self.reduced);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::unseen_apply_failure;

    #[test]
    fn each_apply_failure_is_announced_once_even_if_intermediate_states_were_missed() {
        // 確認・ダウンロードの失敗（オフラインなど）は回数を増やさないので、通知欄は出ない。
        assert!(!unseen_apply_failure(0, 0));
        // 画面が途中の状態を取りこぼしても、回数の増加で検出できる。
        assert!(unseen_apply_failure(1, 0));
        assert!(unseen_apply_failure(3, 1));
        // 通知済みの失敗は繰り返さない。
        assert!(!unseen_apply_failure(1, 1));
    }
}

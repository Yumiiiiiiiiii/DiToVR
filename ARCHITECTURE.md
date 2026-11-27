# DiToVR の内部構造

v0.4.0 から、製品本体は Rust のネイティブ UI（GPUI）です。共有 Core（`src/`）を `desktop/` の `runtime.rs` が起動し、画面はその状態（`View`）を読み、操作は `execute` で送ります。v0.3.x までの Tauri／React 構成は Git 履歴とタグ（v0.3.1 以前）に残っています。最近の内部整理の記録は [docs/refactoring/](docs/refactoring/) にあります。

```mermaid
flowchart LR
    discord["Discord デスクトップ"] -->|"名前付きパイプ / RPC"| notifier["discord/notifier.rs"]
    bot["Bot Gateway"] -->|"プレゼンス"| presence["discord/presence.rs"]
    presence --> gate["discord/receive.rs"]
    notifier --> gate
    gate --> queue["有界通知キュー"]
    queue --> overlay["vr/routing.rs → 独自 / XSOverlay"]
    queue --> diag["診断モードの場合は模擬処理"]
    gpui["desktop/src/main.rs（GPUI）"] --> service["service.rs"]
    service --> runtime["runtime.rs"]
    runtime --> core["共有 Core"]
    gpui --> update["update.rs / update_view.rs"]
```

## 通知・音声・認証

| ファイル | 責務 |
| --- | --- |
| `src/discord/ipc.rs` | Discordの Windows 名前付きパイプ探索、フレーム上限、タイムアウト、PING/PONG |
| `src/discord/notifier.rs`、`context.rs` | OAuthの AUTHORIZE → token交換 → AUTHENTICATE、再接続と購読、自分の通知・重複の除外、サーバー・チャンネル名の期限付き取得 |
| `src/discord/receive.rs`、`presence.rs` | 通常・許可リスト・Bot自動判別のポリシーと Gateway プレゼンス監視 |
| `src/vr/mod.rs` | WebSocket（localhost:42070）、再接続、送信直前のモード・受信可否の再確認、通知パスとJSON |
| `src/vr/avatar.rs` | 送信者アイコン・ギルドメンバー情報の非同期取得とキャッシュ（HTTPS `cdn.discordapp.com`・PNG・上限256 KiB／256×256、最大64件・同時8件） |
| `src/audio.rs` | 音源の検証、MP3/WAVからOgg Vorbisへの変換とキャッシュ。音源は最大16 MiB・120秒 |
| `src/diagnostics.rs`、`src/system/mod.rs` | 件数・理由・時刻のメモリ内診断、DPI処理、SteamVR 終了検知 |

通知の受信条件と表示モードは別。通常通知は `NOTIFICATION_CREATE`、許可リストの会話は `MESSAGE_CREATE` で取得する。Discord RPC の基本権限は `rpc` / `rpc.notifications.read`。リストが空でなければ `messages.read` が加わる。Bot 利用時は同一ユーザーか確認し、オンライン・退席中は通常受信、判定不能・切断時を含むそれ以外は許可リストに制限する。

キューは64件、期限は15秒。切断や期限切れで古い通知を破棄し、復帰後の遅延再送を避ける。通知音のみでは名前・本文・アイコンを表示せず、選択された経路で音を再生する。WebSocket書込成功を VR の描画や再生成功として扱わない。

## VR 表示と SteamVR 連携（作業ツリー）

- `src/vr/routing.rs` は自動・独自・XSOverlay・無効の経路を選ぶ。自動は独自方式が利用できない場合に XSOverlay を選び、結果不明の通知を別経路に再送しない。`overlay_render.rs` が通知を CPU で RGBA に描画し、`overlay_present.rs` が変更された画像を `SetOverlayRaw` に渡す。`overlay_queue.rs` と routing がフェードと表示期間を扱い、`overlay_placement.rs` が位置・幅・不透明度を計算する。[配置仕様](docs/OVERLAY_PLACEMENT.md)
- 送信者アイコンとギルド別表示名は `src/vr/avatar.rs` の取得器とキャッシュ（`AvatarCache`、最大64件・同時8件、個別800ms／全体3秒タイムアウト、成功TTL 600秒・失敗TTL 30秒、429 時は取得成功済みのフォールバック画像を停止残り時間と30秒の長い方でキャッシュ）で非同期に解決する。独自オーバーレイは enqueue を待たず初回描画し、そのカードの初回表示時刻から 800ms の窓内で解決した結果を定常表示中（`alpha >= 1.0`）に最大1回だけ差し替える（フェード中やカード寸法が変わる場合はその場差し替えを省き、次回通知から反映）。XSOverlay 経路は送信タスク側で最大1秒待ってから送る。
- `supervisor.rs` は観測済み XSOverlay の消失を監視し、起動失敗時はバックオフと試行上限を適用する。手動終了と異常終了は区別できない。
- SteamVR Dashboard は OpenVR セッション接続時に作成する。`settings_page.rs` が設定値・入力・コマンド、`overlay_render.rs` が画面描画、`routing.rs` がイベントとスナップショットの受け渡しを担当する。`desktop/src/runtime.rs` の `run_vr_settings_commands` は既存の保存経路を呼び、`SettingsSnapshot` を返す。操作応答待ち中は移動・縦スクロール等を除き入力を制限し、10秒で解除して未保存の画面値を破棄しエラーを表示する。
- Dashboard パネルの転送は `src/vr/d3d11_overlay.rs`（`windows` 0.61）を使う。`GetOutputDevice` で取得した HMD アダプターの LUID に一致する D3D11 デバイス／テクスチャを作成し、初回は `SetOverlayTexture` で登録して `GetOverlayTexture` から共有バックバッファを取得する。通常時は差分矩形（`damage`）だけを `UpdateSubresource` と `CopySubresourceRegion` で共有テクスチャへ部分更新する（方式 C：`d3d11-copy`）。共有テクスチャ未取得時や `VREvent_OverlaySharedTextureChanged`（513）による再取得待ちは `UpdateSubresource`＋`SetOverlayTexture`（フォールバック B：`d3d11-resubmit`）、D3D11 初期化・転送失敗時は `SetOverlayRaw` にフォールバックする。ポインタ点は `src/vr/dashboard.rs` の `DashboardCursor` が専用カーソルオーバーレイを作成時に1度だけ `SetOverlayRaw` で転送し、`SetOverlayTransformCursor` と `SetOverlayCursor` でパネルへ紐づける。移動時は `SetOverlayCursorPositionOverride`（離脱・非表示時は `ClearOverlayCursorPositionOverride` と非表示）のみを呼び、画像を送り直さない。
- `src/vr/startup.rs` は SteamVR スタートアップ用 manifest（`ditovr.vrmanifest`）の登録・解除を扱う。OpenVR セッション接続時に既存セッションの `IVRApplications` で `AddApplicationManifest` と `IdentifyApplication` を自動実行する。登録時は `SetApplicationAutoLaunch` を呼ばず SteamVR 側の自動起動設定に触れない。既に別パスの manifest が登録済みの場合は書き換えず何もしない。通常アンインストール時は NSIS が `--unregister-startup` を呼び、登録済みの場合に限り自動起動を `false` にしてから manifest を外し、ローカル manifest を削除する（`remove_registration`）。Store 版（`store_managed`）は自動登録・解除とも対象外。DLL 探索はドライブ絶対パス、親ディレクトリの reparse point、必要な DLL の通常ファイルを確認し、限定した探索条件で読み込む。署名検証を行うという意味ではない。

Dashboard の世代管理、旧ワーカーの応答、VR draft と UpdateGate の競合は [既知課題](.ai-collab/reports/known-issues-vrsettings-races.md) に記録され、保留中。操作待ち制限は暫定対策であり、競合を解決したものではない。SteamVR・HMD 実機、インストーラーの E2E、Store 実機は未検証。

## 製品の設定・画面・配布

- `src/config/mod.rs` が設定と検証を定義し、`storage.rs` が DPAPI と原子的書き込みを扱う。新しい設定を優先し、旧フォルダーや exe 隣からの移行は `desktop/src/paths.rs` が行う。設定の読込・復号失敗時に元のデータを上書きしない。復号する認証情報は `decode_secrets` に集約している。
- `desktop/src/main.rs` が画面シェルと状態、`refinement.rs` が通知画面、`controls.rs` / `theme.rs` / `motion.rs` が部品・色・動き、`connections.rs` と `allowlist.rs` が接続フォーム、`settings.rs` がスイッチ処理、`draft.rs` が編集内容と保存済みスナップショットを管理する。`shell.rs` は単一起動・トレイ・ウィンドウ表示を扱う。
- `desktop/src/service.rs` が画面と `runtime.rs` の非同期連携を担う。`Runtime::execute` は内部で `block_on` するため、UI スレッドや Tokio のタスク上では呼ばず、背景スレッド（GPUI の background executor／`spawn_blocking`）から呼ぶ。`runtime.rs` は専用の Tokio ランタイムを持ち、コマンドは状態ロックで直列化される（旧 OAuth タスクを止めてから資格情報を差し替えるため）。
- `desktop/src/update.rs` が通常版の署名付き更新（フィード取得、サイズ上限、minisign 署名とバージョン検証、固定配布先、インストーラー起動）、`update_view.rs` が設定画面の更新欄と初回案内を扱う。更新は独自の Tokio ランタイムで動く。Store 版（`microsoft-store` feature）は更新コードを外し、Store が管理する。配布ガイドは [通常更新](docs/AUTO_UPDATE.md) と [Store](docs/MICROSOFT_STORE.md)。
- 起動モード: `--debug`（Discord デスクトップアプリへの RPC 接続で実受信を診断。受信モードが Auto の場合は Bot でプレゼンスを確認。XSOverlay・更新は使わない）、`--ui-preview`（ダミー表示。外部接続・保存・更新なし）。

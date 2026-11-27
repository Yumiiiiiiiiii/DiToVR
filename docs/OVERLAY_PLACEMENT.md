# 独自オーバーレイの配置

Core の `vr::overlay_placement::overlay_placement` は、設定と左右コントローラーの追跡デバイス番号から OpenVR に渡す変換行列、幅、不透明度を返す。デバイス番号の取得、通知経路の選択、OpenVR への適用は呼び出し側が担当する。

作業ツリーでは通知カードを CPU で RGBA に描画し、変更された画像を `SetOverlayRaw` で転送する。表示時のフェードはアルファを更新する。自動方式は独自方式を試し、利用できない場合は XSOverlay を選ぶ。Dashboard パネルは D3D11 共有テクスチャの部分更新（フォールバック付き）と `SetOverlayCursor` 系のポインタ点を使う。SteamVR・HMD 実機での配置・表示は未検証。

| 設定 | 既定値 | 値と単位 |
| --- | --- | --- |
| `OVERLAY_MODE` | `xsoverlay` | `auto`、`native`、`xsoverlay`、`disabled` |
| `OVERLAY_ANCHOR` | `hmd` | `hmd`、`left`、`right`、`world` |
| `OVERLAY_X` / `OVERLAY_Y` / `OVERLAY_Z` | 各 0 | 各 −2.0～2.0 m |
| `OVERLAY_WIDTH_M` | 0.4 | 0.1～1.0 m |
| `OVERLAY_SCALE` | 1.0 | 0.5～2.0 倍 |
| `OVERLAY_ROTATION_DEG` | 0 | −180～180 度 |
| `OVERLAY_OPACITY` | 1.0 | 0.1～1.0 |
| `OVERLAY_DISTANCE_M` | 1.0 | 0.5～3.0 m |

範囲の両端を含む。通常ロードと保存では範囲外の数値、NaN、無限大を拒否する。旧 JSON で省略された項目には既定値を使う。`Config::reset_overlay_placement` はアンカーから距離までの配置・外観設定を既定値に戻し、選択中の通知方式を維持する。

## 座標系と行列

- OpenVR の右手座標系では +X が右、+Y が上、−Z が前方。行優先の 3×4 行列の第4列はメートル単位の平行移動 `(X, Y, Z − DISTANCE_M)`。距離は選択した座標系の −Z 方向への基準オフセット。
- 回転はオーバーレイの中心を通る +Z 軸まわり。正の角度でローカルの +X が +Y に向かう。回転によって平行移動は変わらない。
- `hmd` は HMD（デバイス番号 0）、`left` と `right` は対応するロールの追跡デバイスに対して `SetOverlayTransformTrackedDeviceRelative` を使う。該当するコントローラーが取得できない場合は配置を返さない。
- `world` は SteamVR の Standing 原点を使い、`SetOverlayTransformAbsolute` で固定する。HMD やコントローラーが移動しても変換は変わらない。
- 表示幅は `WIDTH_M × SCALE`。テクスチャの縦横比を保ち、表示高は `表示幅 × テクスチャ高 ÷ テクスチャ幅` とする。`OVERLAY_ASPECT` の設定入力は不要。拡大率は表示寸法に適用し、不透明度は OpenVR のアルファ値に渡す。

## 転送・ポインタ・送信者アイコン・起動登録

- 通知カードの送信者アイコンとギルド別表示名は `src/vr/avatar.rs` の取得器とキャッシュ（`AvatarCache`、最大64件・同時8件、HTTPS `cdn.discordapp.com` の PNG・上限256 KiB／256×256）で非同期に解決する。初回描画は取得完了を待たずに行い、そのカードの初回表示時刻から 800ms 以内に解決した結果を定常表示中（`alpha >= 1.0`）に最大1回だけ差し替える（フェード中や表示寸法が変わる場合はその場差し替えを省く）。
- Dashboard パネル（1280×800、表示幅 2.0 m）の転送は `src/vr/d3d11_overlay.rs`（`windows` 0.61）を使う。HMD アダプターの LUID に一致する D3D11 デバイス／テクスチャを作成し、通常時は `GetOverlayTexture` で取得した共有テクスチャへ差分矩形（`damage`）だけを `UpdateSubresource`＋`CopySubresourceRegion` で部分更新する（方式 C：`d3d11-copy`）。共有テクスチャ未取得時や `VREvent_OverlaySharedTextureChanged`（513）後の再取得待ちは `SetOverlayTexture` による再提出（フォールバック B：`d3d11-resubmit`）、D3D11 初期化・転送失敗時は `SetOverlayRaw` にフォールバックする。
- Dashboard のポインタ点は `src/vr/dashboard.rs` の `DashboardCursor` が専用カーソルオーバーレイを作成時に1度だけ `SetOverlayRaw` で転送し、`SetOverlayTransformCursor` と `SetOverlayCursor` でパネルへ紐づける（パネル幅 2.0 m に対し 8 px 相当の幅）。移動時は `SetOverlayCursorPositionOverride`（離脱・非表示時は `ClearOverlayCursorPositionOverride` と非表示）のみを呼び、画像を送り直さない。
- SteamVR スタートアップ用 manifest（`ditovr.vrmanifest`）は、OpenVR セッション接続時に `src/vr/startup.rs` と既存セッションの `IVRApplications` で自動登録・識別（`AddApplicationManifest` / `IdentifyApplication`）する。登録時は `SetApplicationAutoLaunch` を呼ばず SteamVR 側の自動起動設定に触れない。既に別パスで登録済みの場合は書き換えず何もしない。解除（`--unregister-startup`）では、登録済みの場合に限り自動起動を `false` にしてから manifest を外す（`src/vr/startup.rs` の `remove_registration`）。Store 版（`store_managed`）は対象外。

[Valve OpenVR SDK ヘッダー](https://github.com/ValveSoftware/openvr/blob/master/headers/openvr.h)

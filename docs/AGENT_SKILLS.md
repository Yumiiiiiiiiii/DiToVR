# DiToVR の Agent Skills

## 選定したスキル

| スキル | 導入理由 | 取得時のコミット | ライセンス | 取得元 |
| --- | --- | --- | --- | --- |
| `rust-best-practices` | Core と desktop の Rust API、エラー処理、イディオム、Clippy の確認に使う | `a0c65b6ed81e722606c4d67b8158bb831d825392` | Apache-2.0 | [existential-birds/beagle](https://github.com/existential-birds/beagle) |
| `tokio-async-code-review` | Tokio のタスク寿命、キャンセル、チャネル、ロックをレビューする | `a0c65b6ed81e722606c4d67b8158bb831d825392` | Apache-2.0 | [existential-birds/beagle](https://github.com/existential-birds/beagle) |
| `ffi-code-review` | Windows／OpenVR FFI の ABI、型変換、安全性の前提、リソースの寿命をレビューする | `a0c65b6ed81e722606c4d67b8158bb831d825392` | Apache-2.0 | [existential-birds/beagle](https://github.com/existential-birds/beagle) |
| `review-verification-protocol` | beagle のレビュー用スキルが相対参照する検証手順を同じ位置関係で提供する | `a0c65b6ed81e722606c4d67b8158bb831d825392` | Apache-2.0 | [existential-birds/beagle](https://github.com/existential-birds/beagle) |
| `rust-async-patterns` | Rust の非同期処理を実装するときに、Tokio の並行処理やエラー処理のパターンを確認する | `c96b5f6552dba32e4492307493ee613581430715` | MIT | [wshobson/agents](https://github.com/wshobson/agents/tree/c96b5f6552dba32e4492307493ee613581430715/plugins/systems-programming/skills/rust-async-patterns) |
| `ditovr-openvr-overlay` | XSOverlay 復旧、SteamVR 起動登録、独自通知、Dashboard の DiToVR 固有の設計判断を参照する | プロジェクト内で新規作成 | MIT | [DiToVR](https://github.com/Yumiiiiiiiiii/DiToVR) |
| `ditovr-release-gate` | 公開前の明示許可と既存の Store 公開ゲートを守る | プロジェクト内で新規作成 | MIT | [DiToVR](https://github.com/Yumiiiiiiiiii/DiToVR) |

外部スキルは取得時の `SKILL.md` と参照資料をそのまま保持し、元のライセンスを各ディレクトリの `LICENSE.upstream` に収録する。プロジェクト専用スキルには [DiToVR のライセンス](../LICENSE) が適用される。調達時の記録は [staging の PROVENANCE.md](../.ai-collab/tasks/skills-staging/PROVENANCE.md) を参照。

## 配置

| パス | 用途 |
| --- | --- |
| `.agents/skills/<name>/` | Codex と Antigravity が探索する正本 |
| `.claude/skills/<name>/` | Claude Code 用の同期コピー |
| `.agents/skills.lock.json` | 同期対象と各ファイルの期待 SHA-256 |

ロックは `version: 1` と `skills` 配列を持つ JSON とする。各スキルに `name`、取得元 URL の `source`、`commit`、`license`、`files` を記録する。各ファイルにスキルディレクトリからの相対 `path` と `sha256` を記録し、パス区切りには `/` を使う。プロジェクト内で新規作成したスキルは `source` に DiToVR の URL を使い、取得元コミットがない場合は `commit` を `null` とする。

## 更新手順

1. 採用するコミットを指定して再取得する。本文、参照資料、ライセンス、外部通信や実行を求める指示の有無を審査する。
2. 審査済みの取得物とライセンスを `.ai-collab/tasks/skills-staging/` に置く。`PROVENANCE.md` に取得元とコミットを記録し、`SHA256SUMS.txt` に取得物の SHA-256 を記録して照合する。チェックサム一覧自身は記録対象から除く。
3. 審査済みファイルを正本に反映する。既存の同名スキルは内容と由来を確認し、更新対象と確認できたものだけを更新する。`LICENSE.upstream` を含む全ファイルの SHA-256 と取得元情報をロックに記録する。
4. Windows PowerShell 5.1 または PowerShell 7 で以下を実行する。両方が終了コード `0` なら、ロックに記載された正本と同期コピーが一致している。

   ```powershell
   .\scripts\sync-agent-skills.ps1
   .\scripts\sync-agent-skills.ps1 -Verify
   ```

初回導入時は Codex の書き込みサンドボックスから `.agents/` に書き込めなかったため、オーケストレーターの Claude Code が審査済みの `.ai-collab/tasks/skills-staging/` から配置した。

## 既知の制約

- 同期はローカルで行い、通常ファイルをコピーする。ロックにないスキルのディレクトリは探索対象外で、`.claude/skills/trio` はこのロックに含めない。
- SHA-256 は改行コードを含むファイルのバイト列に対して照合する。正本やコピーを保存する際の文字コード・改行の自動変換に注意する。 `-Verify` は読み取り専用で、不足、未記載ファイル、ハッシュ不一致などを検出すると終了コード `1` を返す。
- 同期はファイルを削除しない。管理対象スキルからファイルを削る更新では、同期コピー内に残った未記載ファイルを確認して整理してから再実行する。
- リポジトリの現行 `.gitignore` は `.agents/` を除外する。正本とロックを新しい環境で使う場合は、別途それらの配置を確認する。

## 導入しなかった候補

- actionbook／zhanghandong の `unsafe-checker` は、候補調査で検証エラーが表示され、審査が完了していないため不採用とした。FFI のレビューには `ffi-code-review` を使う。
- `ovr_overlay` 系と `openvr` crate は実装用ライブラリ。候補調査で Windows／OpenVR 専用の公開 Skill を確認できなかったため、DiToVR 専用の `ditovr-openvr-overlay` を選定した。

## 各 AI での認識結果

| AI | プロジェクト内の探索先 | 認識結果 |
| --- | --- | --- |
| Codex | `.agents/skills` | 7 件すべてを利用可能スキル一覧で認識。指定の 2 件の `SKILL.md` を読み込み確認（2026-11-26、[確認記録](../.ai-collab/reports/p1-probe-codex-codex.md)） |
| Antigravity | `.agents/skills` | 7 件すべてを利用可能スキル一覧で認識。指定の 2 件の `SKILL.md` を読み込み確認（2026-11-26、[確認記録](../.ai-collab/reports/p1-probe-ag-antigravity.md)） |
| Claude Code | `.claude/skills` | Skill ツールで `ditovr-release-gate` の起動を確認（2026-11-26） |

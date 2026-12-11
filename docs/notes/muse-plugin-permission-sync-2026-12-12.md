# プラグイン側の許可同期（2026-12-12、単体テストまで）

状態: プラグインからブリッジへの許可されたノートの一覧の同期と、`museWrite` / `museWriteAck` / `museWriteCancel` のプラグイン側の検査を実装し、単体テストまで。実機確認はこれから。Model API は実装対象外。PR は開いていない。

## 実装した範囲（ブランチ `feat/muse-plugin-permission-sync`、元は `feat/muse-bridge-persistence` の `bd1f7e8d`）

- `plugin/src/musePermission.ts`（新規）
  - ノート ID の検証（`validNoteId`、ブリッジの `musewrite::valid_id` と同じ決まり: 1〜128 字、制御文字・空白なし）。ノート ID は開いているノートのファイルパス。ファイル名が変わる場合の扱いは、実機で確かめる（ADR 0025 の未確認 3）。
  - 許可の一覧の扱い（`parsePermittedNotes` / `grantNote` / `revokeNote` / `permittedNotesMessage`、512 件まで、並べ替え・重複なし）。`museWriteAckMessage`（ID・`ok`・理由 256 字まで）もここに置いたが、送る側はまだない。
  - 全文読み取りは、このスライスでは実装しない。`read_note` はこれまでどおりブリッジの履歴だけを返す。プラグイン SDK で全文が読めるかは未検証であることを、ここにも明記した。
- `plugin/src/protocol.ts`: `ClientMessage` に `musePermissions`（一覧）と `museWriteAck`（ID・成否・理由）を追加。`BridgeMessage` に `museWrite`（ID・ノート ID・文章）と `museWriteCancel`（ID）、`welcome` に `musePermitted`（ブリッジがすでに許可しているノートの一覧）を追加。
- `plugin/src/frames.ts`: `museWrite`（ID・ノート ID は `valid_id`、文章は 1〜2000 字）と `museWriteCancel`（ID）の検査を実装（I39 のプラグイン側）。実配送（文章を手書きで書くこと）は未実装で、フレームの検証だけである。
- `plugin/src/bridgeClient.ts`: `BridgeConnection` に `musePermitted` を追加。接続時に welcome の一覧を `parsePermittedNotes` で読み、通らない一覧は空として扱う。
- `plugin/src/ui/SettingsScreen.tsx`: 「Muse からの書き込み」欄を追加。開いているノート（`noteContext()`、忘れる機能と同じ取り方）のトグルで許可を与え・取り消し、変わるたびに `musePermissions` で一覧をブリッジに送る。welcome の一覧でトグルの初期状態を決める。ノートが開いていないときは、トグルは使えない。
- `plugin/locales/strings.tsv` + `plugin/src/strings.generated.ts`: `sectionMuse` / `musePermissionLabel` / `musePermissionHelp` / `musePermissionNoNote` を en/ja/es/fr で追加（`npm run strings` で生成）。
- `bridge/src/protocol.rs`: `ClientMessage` に `notes`（`musePermissions`。ない場合は拒否。空の一覧は本物の同期）・`ok`（`museWriteAck`。ない場合は拒否）・`reason` を追加。`Welcome` に `musePermitted` を追加（空のときは送らないので、古いプラグインは無視する）。
- `bridge/src/server/mod.rs` / `session.rs`: `Deps` に `muse_write`（`McpService`）を追加。`app.rs` で共有のサービスを渡す。セッションは `musePermissions` を、そのセッションが与えた分だけの差分で反映する（新しく入ったノートを与え、そのセッションが与えたのに一覧から消えたノートを取り消す）。別のセッションが与えた許可や、ディスクから読み戻した許可は、このセッションの一覧が知らないからといって取り消さない。`museWriteAck` は `plugin_ack` に渡す（知らない書き込みの ID は無視する）。不正な一覧・ack は `bad_request` で接続を止める。サービスがないブリッジでは、どちらも `bad_request` になる。
- `bridge/tests/muse_plugin_sync.rs`（新規）: 実物の WebSocket での統合テスト（下記）。
- `docs/spec/interfaces.md`: I39 をプラグイン側の検査込みに更新。I41（`musePermissions` / `museWriteAck`）と I42（welcome の `musePermitted`）を追加。
- `docs/spec/muse-write.md`: P1 の現状をプラグイン同期込みに更新。フレームの注をプラグイン側の検査込みに更新。❓7 を決定（許可はプラグインの設定画面のトグルで与える。Bridge App は一覧の確認と全部止める画面のまま）。

## テスト

- `cargo test -p spellink-bridge --lib`: **393 passed、1 failed**。失敗は `names::dns::tests::over_real_udp_and_tcp`（実 UDP の権限エラー）で、前スライスでも同じ環境で起きていた、今回の変更と無関係のもの。新しい単体テストは 3 件（`protocol` の `musePermissions` / `museWriteAck` / welcome の `musePermitted`）。
- `cargo test -p spellink-bridge --test muse_plugin_sync`: **7 件通過**（welcome の一覧、サービスがないときの welcome、許可の差分反映・取り消し、不正な一覧の拒否、サービスがないときの拒否、ack による書き込みの進行・再キュー・知らない ID の無視、ack の `ok` なしの拒否）。
- `cargo test -p spellink-bridge --test mcp_admin`: 6 件通過。`--test pairing`: 26 件通過。`--test contract`: 1 件通過。
- `cargo test -p spellink-bridge --test server`: 44 passed、1 failed。失敗は `small_frames_are_not_held_back_by_nagle`（タイミングのテスト）で、変更前のベースコピーでも同じく失敗することを確認済み（今回の変更と無関係）。
- プラグイン `npx jest`: **911 passed、32 failed**（全 943 件）。失敗した 32 件はすべて `__tests__/appPage.test.ts`（Bridge App のページのテスト）で、変更前のベースコピーでも同じく 32 件失敗することを確認済み（今回の変更と無関係。`bridge/assets/app/app.js` は触っていない）。新しいテスト `musePermission.test.ts` は全件通過。`frames` / `strings` / `contract` / `bridgeClient` のテストも通過。
- `npx tsc --noEmit`: エラーなし。`npx eslint`（変更したプラグインファイル）: エラーなし、警告 2 件（`SettingsScreen.tsx` の `void` の使い方で、ベースでも同じ 2 件）。
- ビルド警告は 1 件で、前スライスからのもの（`relay.rs` の `Ctrl::McpCall.call_id` 未読）。今回の変更による警告はない。
- `cargo fmt` / `cargo clippy` は、この VM の stable ツールチェーンに入っていないため実行できていない（前スライスと同じ）。

## 未検証・未実装（実機で確かめること）

- Muse のカスタムコネクタからの実際の接続（公開 MCP サーバーへの Bearer 接続、道具呼び出しごとの承認の扱い）は未確認。
- 実物のリレーとブリッジとプラグインをつないだ往復の実機確認（設定画面のトグルで許可を与え、Muse から `append_note` を呼び、プラグイン経由で実際に手書きで追記されること）は未確認。
- プラグイン側の実配送: `museWrite` フレームの検証はできたが、文章を手書きで書くところ（書き込む場所・大きさ・既存の字を避ける設定・ラッソの回答との列の共有）は未実装。プラグインはまだ `museWriteAck` を送らないため、ブリッジの配送は `Delivering` のままになる。実配送は別スライス。
- 全文読み取り: `read_note` はブリッジの履歴だけを返すまま。プラグイン SDK でノートの全文（ページの要素・全文の OCR）が読めるかは未検証。
- ノート ID（ファイルパス）の安定性: ファイル名が変わる場合の扱いは未確認。名前が変わると、許可が別のノートとして扱われる可能性がある。
- ノートの削除（P3）: プラグインからブリッジへの削除の通知は、このスライスでは実装していない。消えたノートの許可は、ブリッジ側では残る。
- プラグインのトグルは、開いているノートだけが対象。ノートの一覧画面からの許可はできない（プラグインはノートの一覧を持たない）。

## ユーザーが実機で確認すべき項目

1. ノートを開いた状態で Spellink の設定を開き、「Muse からの書き込み」欄が出ること。
2. トグルをオンにすると、そのノートが許可され、Bridge App の許可一覧に出ること。オフにすると、許可が消えること。
3. 設定をノートの外（プラグインの一覧）から開いたときは、トグルが使えなくなっていること。
4. 許可したノートで Muse から `append_note` を呼ぶと、ブリッジのキューに入ること（実配送はまだないため、手書きではまだ書かれないこと）。
5. ブリッジを止めて、もう一度起動し、許可の一覧が残っていること（`muse-writes.json`）。
6. 許可していないノートへの `read_note` / `append_note` が断られること。

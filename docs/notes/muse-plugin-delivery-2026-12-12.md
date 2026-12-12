# プラグイン側の実配送（2026-12-12、単体テストまで）

状態: `museWrite` の実配送を実装し、単体テストまで。実機確認はこれから。Model API は実装対象外。PR は開いていない。

## 実装した範囲（ブランチ `feat/muse-plugin-delivery`、元は `feat/muse-plugin-permission-sync` の `fabc5fd8047ebbbda1048a50a47c15a4a354ec15`）

- `bridge/src/protocol.rs`
  - `ClientMessage` の説明に `museReady`・`museWriteLayout` を追加（どちらも既存の項目 `note` / `id`・`layout` を使うため、項目の追加はない）。
  - 送る側の `MuseWrite`（ID・ノート ID・文章）と `MuseWriteCancel`（ID）を新規追加。単体テストで形を固定。
- `bridge/src/server/session.rs`
  - セッションが配送中の書き込みを 1 件だけ持つ（`MuseDelivery`：書き込み ID・文章・`seq`・配置済みかどうか）。1 セッションで同時に走る配送は 1 件まで。
  - `museReady`（W5）：開いているノートの `plugin_ready(note)` を呼び、返ってきた `DeliveryFrame` を `museWrite` として送る。許可がなければ・キューになければ何も送らない。サービスがないとき・ノート ID が不正なときは `bad_request` で接続を止める。
  - `museWriteLayout`（W5 の続き）：`valid_layout` で検査し、通らなければ `bad_request` で接続を止める。配送がない・別の書き込みの ID・2 回目の配置も `bad_request`。通れば `composed_layout()`（`lineTilt` がオンなら slope = `-tan(tiltDegrees)`、`spacing_full` は `fullWidthSpacing/100`、`spacing_half` は `halfWidthSpacing/100`）を適用し、`Composer::new(font, layout, seed_from(write_id))` で文章を描き、`line` フレーム（`seq` 付き）と `done` フレーム（`text`・`missing`・`truncated`・`pages`・`elapsedMs`）を、ラッソの回答と同じ形で流す。
  - フォントがない（`deps.font` が `None`）ときの扱い（決定）：`provider_failed` にはしない。ack 相当の失敗として扱い、`plugin_ack(id, false, "no_handwriting_data")` を呼ぶので、試行が残っていれば Queued（W10）、尽きていれば Failed（W11）になる。プラグインには `error`（`no_handwriting_data`）を送り、終わりを知らせる。プラグインはその `error` に対して ack を送らない（ブリッジがすでに書き込みを進めたため）。
  - `museWriteAck`：これまでどおり `plugin_ack` に渡すが、配送中の書き込みへの ack なら配送を片付ける（次の `museReady` で次の書き込みが始まる）。
  - セッションの終了時（`run` の終わり）：配送中の書き込みへ `plugin_leaves` を呼ぶ（W6、キューに戻る。書いた分は残す）。
  - `cancel_muse_delivery`（W7 の送り手）：`museWriteCancel` を送る仕組みを用意したが、呼ぶ側（Bridge App・MCP の取り消し操作）の配線はこれから。
- `plugin/src/museDelivery.ts`（新規）
  - `appendLayout(ctx, lastBottom, settings)`：`answerLayout` と同じ数式・同じ値（余白は幅の 6%、`charSize` は `width / 30` を 24〜96 に収める、`maxPages` は `1 + MAX_EXTRA_PAGES`（2）、続きのページは上の余白 `continueTop = margin`）。`x` は余白（追記にはラッソのような「下に書く」起点がない）、`y` は最下端 + `charSize * 0.6`、ページが空・新しいページなら上の余白。純粋な図形には設定は要らないため、3 つ目の引数は形だけ残して未使用扱い（`_settings`）。
  - 配置：`avoidOverwriting` がオンなら `readPage`＋`boxesOf`（`SCAN_BUDGET_MS` 2500）で今のページの字の最下端を求め、`freeLimit` で開始ページの到達上限（`startLimit`）を決める。最下端 + `charSize` がページ下限を超える、または `startLimit - y < charSize` なら、新しいページを挿入して上の余白から書く。`freeLimit` に渡す選択範囲は、開始位置より上の領域（そこに入る字は、もともと `bottom <= startY` で無視されるため、選択範囲は何も余計に無視しない）。`avoidOverwriting` がオフならページを読まず、新しいページを挿入して上の余白から書く（既存の字に重ねないための安全側の決め手。追記にはラッソのような起点がないため）。
  - `MuseDelivery` クラス：1 接続につき 1 つ。`museWrite` を直列の列（promise chain）で 1 件ずつ処理する（I3、ノートごと先着順。ブリッジ側もノートごと FIFO）。`line` フレームは `STROKES_PER_STEP` = 15 ずつ `writeStrokesAt` で書く（ページが足りなければ `insertPageAfter` で挿入する。`done` で ack `ok=true`。失敗は ack `ok=false`・理由つき。理由は短い符号（`note_closed` / `note_mismatch` / `not_permitted` / `busy` / `timeout` / `write_failed`）で、文章は含まない。ノートが閉じた場合は ack `ok=false`・理由 `note_closed` とし、ブリッジは WriteFails（W10/W11）として再試行扱いにする（書いた分は残す）。
  - ラッソの回答との列の共有：AskFlow の書き込みの列は AskFlow インスタンスの私有で、MuseDelivery から直接共有できない。最善の努力として、配送開始前に `askController.getAskState().finished` を確認し、回答中なら最大 30 秒まで待ってから始め、待っても終わらなければ ack `ok=false`・理由 `busy` とする。真の共有キュー（AskFlow と MuseDelivery で 1 つの列）への統合は残課題。
  - `museWriteCancel`：書き込みを止め、書いた分は残し、ack は送らない。接続が閉じたら同じ扱い（`stop()`、ブリッジは W6 でキューに戻す）。ブリッジからの `error` フレーム（フォントなしの終わりの合図）も、ack なしで終わる。
  - ack のあと、ノートがまだ開いていて許可されたままなら、もう一度 `museReady` を送って次の書き込みを引き出す。
- `plugin/src/protocol.ts`：`ClientMessage` に `museReady`（ノート ID）・`museWriteLayout`（書き込み ID・配置）を追加。`museWriteAck`・`museWrite` の説明を「送る側はまだない」から実装済みに更新。
- `plugin/src/musePermission.ts`・`plugin/src/frames.ts`：`museWriteAckMessage` と `museWrite` の検査の説明を、実配送が `museDelivery.ts` にあることに更新（検査そのものは変わらない）。
- `plugin/src/ui/SettingsScreen.tsx`：接続後、開いているノートが許可されていれば `museReady` を送る。許可を与えたとき（トグルをオンにしたとき）も `museReady` を送る。`onMessage` で `museWrite` / `museWriteCancel` / `line` / `done` / `error` を `MuseDelivery` に渡す（`settings`・`historyCleared` の既存の扱いは変えない）。接続が閉じたら配送中の書き込みを止める。設定画面を閉じると接続が閉じるため、配送もそこで止まる。
- `docs/spec/muse-write.md`：W5・W6・W9・W10・W11 の「現状」を実装済みに更新。W7 は `museWriteCancel` の送り手まで実装・取り消し操作の配線はこれから、と更新。フレームの表に `museReady`・`museWriteLayout` を追加し、配送が設定画面の接続の上で動くこと、常駐リスナーは範囲外であること、配置の流用（`answerLayout`・`freeLimit`・15 ストロークずつ・`avoidOverwriting` がオフなら新しいページ）と、真の共有キューが残課題であることを明記。
- `docs/spec/interfaces.md`：I39 の状態を実装済みに更新（実配送まで実装済み・テストあり。実機未確認。全文読み取りは未実装のまま）。I43（`museReady` / `museWriteLayout` / 配送の `line`・`done`、フォントなしの `error`）を追加。

## テスト

- プラグイン `npx jest __tests__/museDelivery.test.ts`：**24 件通過**（`appendLayout` の数式・新しいページ・`freeLimit` による `startLimit`、直列の列の順序、ack ok / ok=false（`not_permitted`・`note_mismatch`・`busy`・`write_failed`）、未許可ノート・ノート ID 不一致の拒否、`museWriteCancel` で書いた分が残ること・ack なし、ブリッジからの `error` で ack なし、接続を閉じたら書いた分が残ること、`museWriteLayout` メッセージの形、15 ストロークずつの書き込み、続きのページの挿入、遅れた `line` フレームの無視）。
- ブリッジ `cargo test -p spellink-bridge --test muse_plugin_sync`：**17 件通過**（既存 7 件＋新規 10 件：`museReady` → `museWrite`、`museWriteLayout` → `line`（ストローク入り）→ `done`、ack ok=true → Written、ack ok=false → Queued（再試行・もう一度配送できること）、未許可ノートの `museReady` には何も送らない、サービスなし・ノート ID 不正の `museReady` は `bad_request`、不正な layout・配送なしの layout は `bad_request`、フォントなしは `error`（`no_handwriting_data`）で Queued に戻ること、セッション終了で Delivering→Queued）。
- `cargo test -p spellink-bridge --lib`：**395 passed、1 failed**。失敗は `names::dns::tests::over_real_udp_and_tcp`（実 UDP の権限エラー）で、変更前のベースコピーでも同じく失敗することを確認済み（今回の変更と無関係）。新しい単体テストは 2 件（`protocol` の `museReady` / `museWriteLayout` の読み取りと `MuseWrite` / `museWriteCancel` の形）。
- `cargo test -p spellink-bridge --test mcp_admin`：6 件通過。`--test pairing`：26 件通過。`--test contract`：1 件通過。
- `cargo test -p spellink-bridge --test server`：44 passed、1 failed。失敗は `small_frames_are_not_held_back_by_nagle`（タイミングのテスト）で、変更前のベースコピーでも同じく失敗することを確認済み（今回の変更と無関係）。
- プラグイン `npx jest`：**935 passed、32 failed**（全 967 件）。失敗した 32 件はすべて `__tests__/appPage.test.ts`（Bridge App のページのテスト）で、変更前のベースコピーでも同じく 32 件失敗することを確認済み（今回の変更と無関係。`bridge/assets/app/app.js` は触っていない）。新しいテスト `museDelivery.test.ts` は全件通過。`frames` / `strings` / `contract` / `bridgeClient` / `musePermission` のテストも通過。
- `npx tsc --noEmit`：エラーなし。`npx eslint`（変更したプラグインファイル）：エラーなし、警告 4 件（`museDelivery.ts` の `void` の使い方で、ベースの `askFlow.ts` でも同じ種類の警告が 2 件ある）。
- ビルド警告は 1 件で、前スライスからのもの（`relay.rs` の `Ctrl::McpCall.call_id` 未読）。今回の変更による警告はない。
- `cargo fmt` / `cargo clippy` は、この VM の stable ツールチェーンに入っていないため実行できていない（前スライスと同じ）。

## 字の大きさなどの確認結果（流用した設定・関数・値）

- 描画はブリッジ側だけ：`bridge/src/layout.rs` の `Composer`（`push` / `finish`、`LINE_HEIGHT` 1.45、`FRAGMENT_CHARS` 8）と `bridge/src/glyphs.rs` のフォント。プラグインにはフォントがなく、文章をストロークに変換しない。
- `session.rs` の `composed_layout()`：`lineTilt` がオンなら slope = `-tan(tiltDegrees)`、`spacing_full` は `fullWidthSpacing/100`（既定 100、範囲 100〜140）、`spacing_half` は `halfWidthSpacing/100`（既定 110、範囲 100〜160）。`museWriteLayout` でも同じ経路（`answer()` と同じ `composed_layout`＋`Composer::new(font, layout, seed_from(write_id))`）。
- プラグイン側の配置は `askFlow.ts` の `answerLayout()` と同じ数式・同じ値：margin = `round(width * 0.06)`、charSize = `clamp(width/30, 24, 96)`、`maxPages` = `1 + MAX_EXTRA_PAGES`（`frames.ts` で `MAX_EXTRA_PAGES` = 2）、`continueTop` = margin。追記では `x` は margin、`y` は最下端 + `charSize * 0.6`。
- 既存の字を避ける設定は `freeSpace.ts` の `freeLimit()`（選択範囲内の字は無視、横帯に重なる字の手前で止める、gap あり）と `sdk.ts` の `readPage()` / `boxesOf()`（保存してから全ページ要素を読む、`SCAN_BUDGET_MS` 2500）。追記でも同じ組み合わせ。
- 書き込みは `askFlow.ts` の `writeLine()` と同じやり方：`writeStrokesAt(filePath, page, strokes, pen)`（`currentPen()` で今のペン、マーカは細字に置換）、1 回に `STROKES_PER_STEP` = 15 ストロークずつ、ページが足りなければ `insertPageAfter` で挿入する。

## 未検証・未実装（実機で確かめること）

- Muse のカスタムコネクタからの実際の接続（公開 MCP サーバーへの Bearer 接続、道具呼び出しごとの承認の扱い）は未確認。
- 実物のリレーとブリッジとプラグインをつないだ往復の実機確認（設定画面を開き、許可したノートで Muse から `append_note` を呼び、プラグイン経由で実際に手書きで追記されること）は未確認。特に、設定画面を開いたままにしないと配送が走らないこと、設定画面を閉じると配送が止まってキューに戻ることを確かめる。
- 全文読み取り：`read_note` はブリッジの履歴だけを返すまま。プラグイン SDK でノートの全文（ページの要素・全文の OCR）が読めるかは未検証。
- 常駐リスナー：配送は設定画面の接続の上でしか動かない。設定画面を開いていないときに書き込みが届いても、プラグインは受け取らない。バックグラウンドで受け取る仕組みは未実装。
- AskFlow との真の共有キュー：配送は回答が終わるのを最大 30 秒待つだけ。回答が 30 秒を超えて続く場合、追記は `busy` で失敗してキューに戻る（試行回数を 1 回使う）。回答と追記が本当に 1 つの列で並ぶ統合は未実装。
- `museWriteCancel` を起こす側（Bridge App・MCP の取り消し操作）の配線は未実装。セッションが送る仕組みとプラグイン側の受け取りはある。
- ノート ID（ファイルパス）の安定性：ファイル名が変わる場合の扱いは未確認。名前が変わると、許可が別のノートとして扱われる可能性がある。
- ノートの削除（P3）：プラグインからブリッジへの削除の通知は、このスライスでは実装していない。消えたノートの許可は、ブリッジ側では残る。

## ユーザーが実機で確認すべき項目

1. ノートを開いた状態で Spellink の設定を開き、「Muse からの書き込み」のトグルがオンになっていること。
2. 設定画面を開いたまま、Muse から `append_note` を呼ぶと、開いているノートの末尾（既存の字の下）に手書きで追記されること。
3. 既存の字がページの下の方まであるノートでは、新しいページに追記されること。
4. 設定で「既存の字を避ける」をオフにしたときは、追記が必ず新しいページに書かれること（既存の字に重ならないこと）。
5. 設定画面を閉じた状態で `append_note` を呼ぶと、すぐには書かれず、設定画面を開き直すと配送されること（キューに残っていること）。
6. 配送中に設定画面を閉じると、書いた分は残り、残りは次に設定画面を開いたときに配送されること。
7. ラッソで質問して回答が書かれている最中に追記が来た場合、回答が終わるまで待つか、`busy` でキューに戻ること（実機での挙動を確認）。

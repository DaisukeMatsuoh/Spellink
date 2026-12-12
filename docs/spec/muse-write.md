# Muse からの書き込み（`muse-write`）の状態遷移表

対象: Muse パーソナルエージェント（Muse）が、MCP で、許可されたノートに書き込む流れ（ADR 0025）。ラッソからの ask（`docs/spec/ask-flow.md`・`bridge-run.md`）とは、別の流れである。Muse が起点で、ノートに書き込む。プロンプトへの応答ではなく、相棒からの追記である。

**この文書の表が、コードの表の元データ。** 表を直す → 生成（`npm run spec`、ask-flow.md・bridge-run.md と同じ書式）→ ハンドラ（処理）を足す、の順。テストが、文書とコードの表が一致していること、全マスが定義されていること、遷移先が実在することを確かめる。

書式（機械が読む。守ること）: マスは、`—<注>`（起こりえない）、`×<注>`（起きるが無視する）、`×A10`（無視するが、処理 A10 で記録する）、`A4→Failed`（処理して、遷移）、`A2`（処理して、その状態のまま）。状態名・イベント名・処理 ID は、下の定義の表にあるものだけ。注は小文字 1 文字（下の「注」）。

## 不変条件（どの状態でも成り立つこと）

- I1: 1 つの書き込み ID には、**ちょうど 1 つ**の終わりの結果（`written` / `failed` / `cancelled`）がある。終わったあとに、同じ ID で、もう 1 回、書くことはない（重複の防止）。
- I2: 許可されていないノートには、**どの段でも書かない**。リレー・ブリッジ・プラグインの、どの段でも、許可を確認する。1 段でも、許可がなければ、断る。
- I3: 同じノートへの書き込みは、**先着順**である。あとの書き込みが、前の書き込みを追い越すことはない。ノートを変える依頼は、1 つの列を通して 1 本ずつ送る（ADR 0014 P5）。
- I4: リレーとブリッジは、ノートの文章を、**記録しない・保存しない**。記録するのは、道具の名前・結果・時刻・大きさだけである（ADR 0025）。
- I5: 書き込みのキューは、**ブリッジだけが持つ**。リレーは、文章を預かってキューに入れない。ブリッジが止まっているとき、Muse の呼び出しは、リレーで断る。
- I6: 書き込みの ID が重複したら、既存の書き込みの結果を返す。既存の書き込みには触れない（bridge-run.md の R1・E2 と同じ）。

## 値の決まり（案。❓は、決めるまで現状のまま）

| 項目 | 値（案） | 備考 |
|---|---|---|
| 書き込みの文章の長さ | 2000 字まで ❓ | ask の質問は 4000 字まで。追記は、それより短くする案 |
| ノート ID | 1〜128 字、決まった文字種 ❓ | 安定した ID かは、実機で確かめる（ADR 0025 の未確認 3） |
| リレー→ブリッジの待ち時間 | 10 秒 ❓ | 中継の `ACCEPT_TIMEOUT` と同じ。ブリッジが、10 秒で返事をしなければ、リレーは「ブリッジが応答しない」として断る |
| 書き込みの配送の試行 | 最大 3 回 ❓ | 3 回失敗したら、Failed にする。試行の間は、Queued に戻る |
| キューの保持期間 | 7 日 ❓ | 7 日たっても、端末がつながなければ、Expired（Failed の一種）にする。期間は、利用者に確認する |
| 終わった書き込みの保持 | 24 時間・16 件 ❓ | bridge-run.md の run（10 分・16 件）より長くする案。Muse が、状態をあとから聞けるようにする |
| SDK の呼び出しの時間切れ | 保存・読み取り・ページ挿入は 60 秒 ❓ | ask-flow.md と同じ |

## 表 1: 書き込み 1 件（ブリッジ側）

### 状態

| 状態 | 意味 |
|---|---|
| NoWrite | その ID の書き込みはない（まだ、または忘れた） |
| Checking | リレーからの呼び出しを受け、検証中（許可・形・長さ） |
| Queued | 検証に通った。端末がつながる・ノートが開くのを待っている |
| Delivering | プラグインに、書き込みを送っている（端末が接続し、ノートが開いている） |
| Written | 書き込みが終わった（終了状態） |
| Failed | 書き込みが失敗した（終了状態。理由つき） |
| Cancelled | 書き込みが取り消された（終了状態） |

### イベント

| イベント | 意味 |
|---|---|
| MuseCall | 新しい ID の書き込みの呼び出し（リレーから） |
| MuseCallRepeats | すでにある ID と同じ ID の呼び出し |
| Valid | 検証に通った |
| Invalid | 検証に通らなかった（許可なし・形・長さを含む） |
| PluginReady | プラグインが接続し、そのノートが開き、許可がオンになった |
| PluginLeaves | プラグインの接続が終わった、ノートが閉じた、許可が取り消された |
| Written | プラグインが、書き込みが終わったと答えた |
| WriteFails | プラグインが、書き込みが失敗したと答えた、または時間切れになった |
| Cancel | 利用者が、Bridge App かプラグインで、取り消した |
| Expire | キューの保持期間（7 日。案）が切れた |
| Swept | 終わった書き込みの保持期限（24 時間・16 件。案）が切れ、または件数上限の掃除 |
| BridgeStops | ブリッジの停止・再起動 |

### 状態遷移表

| 状態＼イベント | MuseCall | MuseCallRepeats | Valid | Invalid | PluginReady | PluginLeaves |
|---|---|---|---|---|---|---|
| **NoWrite** | W1→Checking | —a | —b | —b | —c | —c |
| **Checking** | —a | W2 | W3→Queued | W4→Failed | —c | —c |
| **Queued** | —a | W2 | —b | —b | W5→Delivering | ×d |
| **Delivering** | —a | W2 | —b | —b | —c | W6→Queued |
| **Written** | —a | W2 | —b | —b | —c | —c |
| **Failed** | —a | W2 | —b | —b | —c | —c |
| **Cancelled** | —a | W2 | —b | —b | —c | —c |

| 状態＼イベント | Written | WriteFails | Cancel | Expire | Swept | BridgeStops |
|---|---|---|---|---|---|---|
| **NoWrite** | —e | —e | ×f | —g | —g | ×h |
| **Checking** | —e | —e | W7→Cancelled | —g | —g | ×h |
| **Queued** | —e | —e | W7→Cancelled | W8→Failed | —g | ×h |
| **Delivering** | W9→Written | W10→Queued / W11→Failed [試行回数で分かれる] | W7→Cancelled | —g | —g | ×h |
| **Written** | ×i | ×i | ×i | ×i | W12→NoWrite | ×h |
| **Failed** | ×i | ×i | ×i | ×i | W12→NoWrite | ×h |
| **Cancelled** | ×i | ×i | ×i | ×i | W12→NoWrite | ×h |

### 処理（Action）

| 処理 | 内容 | 現状 | テスト |
|---|---|---|---|
| W1 | 書き込みを作り、検証を始める。ID・ノート ID・文章の長さ・許可を確認する | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `MuseWriteService`、単体テストまで。実機未確認） | — |
| W2 | 重複した ID: 既存の書き込みの結果（`written` / `failed` / `cancelled` / `queued` / `delivering` の状態）を返す。既存の書き込みには触れない | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `MuseWriteService`、単体テストまで。実機未確認） | — |
| W3 | 検証に通った: キューに入れる。Muse への返り値は、`queued` と、書き込みの ID である | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `MuseWriteService`、単体テストまで。実機未確認） | — |
| W4 | 検証に通らなかった: `failed`（理由つき）にする。理由は、`not_permitted` / `bad_request` / `note_not_found` のどれかである。文章は、キューに入れない | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `MuseWriteService`、単体テストまで。実機未確認） | — |
| W5 | 配送を始める: プラグインに、`museWrite` のフレーム（ID・ノート ID・文章）を送る。試行回数を 1 増やす | 実装済み（2026-12-12。プラグインが設定画面の接続で `museReady`（開いているノート）を送ると、セッションが `plugin_ready(note)` を呼び、返ってきた `DeliveryFrame` を `museWrite` として送る。許可がなければ何も送らない。プラグインは追記の配置を `museWriteLayout` で返し、ブリッジは `valid_layout` で検査して `composed_layout`＋`Composer::new(font, layout, seed_from(write_id))` で文章を描き、`line`（`seq` 付き）・`done` フレームをラッソの回答と同じ形で流す。フォントがないときは `provider_failed` にはせず、ack 相当の失敗（W10/W11）として扱い、`error`（`no_handwriting_data`）を送ってプラグインに終わりを知らせる。単体・統合テストまで） | — |
| W6 | 配送中に、端末が離れた: キューに戻る。書いた分は、巻き戻さない。プラグインが、書いた分を、次につないだときに、ブリッジに知らせる | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `plugin_leaves`、再起動で Delivering が Queued に戻るのも同じ扱い。2026-12-12: セッションの終了時に配送中の書き込みへ `plugin_leaves` を呼ぶところまで実装し、統合テストまで。プラグインがノートが閉じたことを知らせるのは、ack `ok=false`・理由 `note_closed` で、ブリッジは WriteFails（W10/W11）として再試行扱いにする。書いた分は残す） | — |
| W7 | 取り消す: キューにあれば、キューから外す。配送中であれば、プラグインに、取り消しを送る。書いた分は残す（巻き戻さない） | 一部実装済み（2026-12-11。キューから外すところまで `bridge/src/musewrite.rs` の `cancel`。2026-12-12: セッションが `museWriteCancel` を送る仕組み（`cancel_muse_delivery`）と、プラグイン側の受け取り（書き込みを止め、書いた分は残し、ack は送らない）まで実装し、単体テストまで。取り消しを起こす側（Bridge App・MCP の取り消し操作）の配線はこれから） | — |
| W8 | 保持期間が切れた: `failed`（理由 `expired`）にする。キューから外す | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `MuseWriteService`、単体テストまで。実機未確認） | — |
| W9 | 書き込みが終わった: `written` にする。結果を保存する。Muse は、`get_write_status` で、あとから状態を聞ける | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `plugin_ack`、単体テストまで。2026-12-12: プラグインが書き終わったら `museWriteAck`（`ok=true`）を送るところまで実装し、統合テストまで。実機未確認） | — |
| W10 | 書き込みが失敗した（試行回数が残っている）: キューに戻る。失敗の理由を記録する | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `plugin_ack`、単体テストまで。2026-12-12: プラグインが `museWriteAck`（`ok=false`・理由つき）を送るところまで実装し、統合テストまで。理由は短い符号（`note_closed` / `note_mismatch` / `not_permitted` / `busy` / `timeout` / `write_failed`）で、文章は含まない。実機未確認） | — |
| W11 | 書き込みが失敗した（試行回数が尽きた）: `failed`（理由つき）にする | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `plugin_ack`、単体テストまで。2026-12-12: プラグインからの `museWriteAck`（`ok=false`）で進むところまで、統合テストまで。実機未確認） | — |
| W12 | 終わった書き込みを忘れる | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `MuseWriteService`、単体テストまで。実機未確認） | — |

### 注

- a: 新しい ID でなければ MuseCall ではない（MuseCallRepeats になる）。
- b: 検証は Checking の間だけ。Checking 以外では、検証の結果は来ない。
- c: プラグインの出来事は、Queued・Delivering の間だけ、書き込みの状態を変える。Checking の間は、プラグインの出来事は、書き込みには関係しない。
- d: キューに入っている間に、プラグインが離れても、キューに残る。離れる前から、キューにあったからである。
- e: 書き込みが終わっていないのに、Written・WriteFails は来ない。
- f: 知らない ID の取消は無害なので無視する。
- g: 保持期間・掃除は、Queued・Written・Failed・Cancelled だけが対象で、NoWrite・Checking・Delivering には対象がない。
- h: ブリッジの停止・再起動で、キューと許可の一覧は、ディスクの `muse-writes.json`（0600）から読み戻す（2026-12-11 に決定・実装）。検証中の書き込み（Checking）は、ディスクに書かないので、再起動では消える。配送中（Delivering）の書き込みは、キューに戻る（W6）。端末の `resume` は、`unknown_write` になる（ADR 0013 の限界と同じ）。
- i: 終わったあとに、書き込みの結果が来ても、無視する（不変条件 I1）。終わったあとの、遅れた結果は、記録だけする。

## 表 2: 許可（ノートごと）

### 状態

| 状態 | 意味 |
|---|---|
| Off | そのノートは、Muse パーソナルエージェントに許可されていない（既定） |
| On | そのノートは、Muse パーソナルエージェントに許可されている（読む・書く） |
| Suspended | Bridge App の「全部止める」がオンで、許可が一時的に止まっている |

### イベント

| イベント | 意味 |
|---|---|
| Grant | 利用者が、プラグインで、そのノートについて「Muse パーソナルエージェントに読ませる・書かせる」をオンにした |
| Revoke | 利用者が、プラグインで、そのノートについてオフにした |
| KillOn | 利用者が、Bridge App で「Muse からの書き込みを止める」を押した |
| KillOff | 利用者が、Bridge App で「Muse からの書き込みを止める」を、元に戻した |
| TokenRotated | MCP のトークンを作り直した |
| NoteDeleted | そのノートが、端末で消えた |
| WriteArrives | Muse からの書き込みの呼び出しが、ブリッジに届いた |
| BridgeStops | ブリッジの停止・再起動 |

### 状態遷移表

| 状態＼イベント | Grant | Revoke | KillOn | KillOff | TokenRotated | NoteDeleted | WriteArrives | BridgeStops |
|---|---|---|---|---|---|---|---|---|
| **Off** | P1→On | ×a | P2→Suspended | ×b | ×c | P3→Off | P4 | ×d |
| **On** | ×a | P1→Off | P2→Suspended | ×b | P5→Off | P3→Off | P4 | ×d |
| **Suspended** | P1 | P1→Off | ×a | P6 | P5→Off | P3→Off | P4 | ×d |

### 処理（Action）

| 処理 | 内容 | 現状 | テスト |
|---|---|---|---|
| P1 | 許可の状態を変える（Grant は、Suspended の間は、記録だけして、状態は Suspended のままにする。KillOff で、On に戻る）。許可の一覧を、ブリッジに保存する（0600） | 実装済み（2026-12-11。状態遷移は `bridge/src/musewrite.rs` の `PermissionTable`、許可の一覧のディスクへの保存・読み戻しは `bridge/src/musewrite_store.rs` の `muse-writes.json`（0600、変更のたびに保存）、単体テストまで。2026-12-12: プラグインからの許可の同期を実装。プラグインの設定画面のトグルで与え、開いているノートの許可を `musePermissions` でブリッジに送る。ブリッジは、そのセッションが与えた分だけを差分で反映し、保存する。実機未確認） | — |
| P2 | 全部止める: Suspended にする。キューにある書き込みは、そのまま置く。新しい書き込みは、断る | 実装済み（2026-12-11。Bridge App の「Muse からの書き込みを止める」・`PermissionTable::kill_on_all`、単体テストまで。実機未確認） | — |
| P3 | ノートが消えた: Off にする。キューにある、そのノートへの書き込みは、Failed（理由 `note_not_found`）にする | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `note_deleted`、単体テストまで。プラグインからの実通知は未確認） | — |
| P4 | 書き込みの呼び出しが届いた: 許可の状態を確認する。Off・Suspended なら、断る（W4）。On なら、通す | 実装済み（2026-12-11。`bridge/src/musewrite.rs` の `allows_write` を `append_note`・`read_note`・`plugin_ready` で確認、単体テストまで。実機未確認） | — |
| P5 | トークンを作り直した: Off にする。古いトークンでの書き込みは、リレーで断る。許可を、もう一度、与え直す必要がある | 実装済み（2026-12-11。Bridge App のトークン作り直し・`PermissionTable::token_rotated_all`、古いハッシュの取り消しは制御用の接続でリレーに送る（`mcp_token_revoke`）、単体テストまで。実機未確認） | — |
| P6 | 全部止めるのを、元に戻す: Grant の記録があれば、On に戻る。なければ、Off のままにする | 実装済み（2026-12-11。Bridge App のキルスイッチ解除・`PermissionTable::kill_off_all`、単体テストまで。実機未確認） | — |

### 注

- a: すでにその状態なので、無視する。
- b: 止めていないのに、元に戻すことはない。
- c: トークンの作り直しは、Off のノートには、影響しない。
- d: 許可の一覧は、ディスクの `muse-writes.json`（0600）に保存する。ブリッジの再起動で、読み戻す（2026-12-11 に実装）。

## 表 3: リレーの MCP の呼び出し 1 件

### 状態

| 状態 | 意味 |
|---|---|
| NoCall | その呼び出しはない |
| CheckingAuth | MCP のトークンを確認中 |
| Forwarding | ブリッジに、呼び出しを渡している |
| WaitingBridge | ブリッジからの返事を待っている |
| Done | 呼び出しが終わった（終了状態） |
| Failed | 呼び出しが失敗した（終了状態） |

### イベント

| イベント | 意味 |
|---|---|
| Call | Muse から、MCP の道具の呼び出しが届いた |
| AuthOk | トークンが、そのブリッジの部屋に結びついている |
| AuthFail | トークンが、結びついていない、または、回数制限を超えた |
| BridgeAnswers | ブリッジが、返事をした（`queued` / `written` / `failed` のどれか） |
| BridgeOffline | ブリッジが、つながっていない |
| BridgeTimeout | ブリッジが、10 秒で返事をしなかった |
| BridgeError | ブリッジが、エラーを返した |
| BridgeStops | リレーの停止・再起動 |

### 状態遷移表

| 状態＼イベント | Call | AuthOk | AuthFail | BridgeAnswers | BridgeOffline | BridgeTimeout | BridgeError | BridgeStops |
|---|---|---|---|---|---|---|---|---|
| **NoCall** | R1→CheckingAuth | —a | —a | —a | —a | —a | —a | ×b |
| **CheckingAuth** | —c | R2→Forwarding | R3→Failed | —a | —a | —a | —a | ×b |
| **Forwarding** | —c | —a | —a | —a | R4→Failed | R5→Failed | R6→Failed | ×b |
| **WaitingBridge** | —c | —a | —a | R7→Done | R4→Failed | R5→Failed | R6→Failed | ×b |
| **Done** | —c | —a | —a | ×d | ×d | ×d | ×d | ×b |
| **Failed** | —c | —a | —a | ×d | ×d | ×d | ×d | ×b |

### 処理（Action）

| 処理 | 内容 | 現状 | テスト |
|---|---|---|---|
| R1 | 呼び出しを受け、トークンのハッシュを確認する。トークンそのものは、保存しない | 実装済み（2026-12-11。`bridge/src/relmcp.rs` の `McpGateway`・`mcp_token_hash`、単体テストまで。実機未確認） | — |
| R2 | 認可に通った: ブリッジの制御用の接続に、呼び出しを渡す。文章は、記録しない | 実装済み（2026-12-11。`bridge/src/relay.rs` の `call_bridge_mcp`・`Ctrl::McpCall`、単体テストまで。実機未確認） | — |
| R3 | 認可に通らなかった: `failed`（理由 `unauthorized` / `rate_limited`）にする。文章は、ブリッジに渡さない | 実装済み（2026-12-11。`bridge/src/relmcp.rs` の `McpGateway`、単体テストまで。実機未確認） | — |
| R4 | ブリッジがつながっていない: `failed`（理由 `bridge_offline`）にする。リレーは、文章を預からない | 実装済み（2026-12-11。`bridge/src/relay.rs` の `call_bridge_mcp`、単体テストまで。実機未確認） | — |
| R5 | ブリッジが、10 秒で返事をしなかった: `failed`（理由 `bridge_timeout`）にする | 実装済み（2026-12-11。`bridge/src/relay.rs` の `call_bridge_mcp`（10 秒）、単体テストまで。実機未確認） | — |
| R6 | ブリッジが、エラーを返した: そのエラーを、Muse に返す。文章は、記録しない | 実装済み（2026-12-11。`bridge/src/relmcp.rs` の `McpGateway`、単体テストまで。実機未確認） | — |
| R7 | ブリッジが、返事をした: その返事を、Muse に返す。`queued` の場合、書き込みは、ブリッジのキューにある | 実装済み（2026-12-11。`bridge/src/relmcp.rs` の `McpGateway`、単体テストまで。実機未確認） | — |

### 注

- a: その状態では、そのイベントを生む処理が動いていない。
- b: メモリ上のみ。リレーの停止で、呼び出しは失われる。Muse は、もう一度、呼び直す。
- c: 1 つの呼び出しの間は、新しい呼び出しは、別の呼び出しになる。この呼び出しには関係しない。
- d: 終わったあとに、ブリッジの結果が来ても、無視する（記録だけする）。

## 道具（MCP）の決まり（案）

| 道具 | 引数 | 返り値 | 備考 |
|---|---|---|---|
| `list_permitted_notes` | なし | 許可されたノートの一覧（ノート ID・見出し・最終更新） | 許可されていないノートは、出さない |
| `read_note` | `note_id`、文字数の上限 | OCR で読んだ文章。端末がつながっていないときは、ブリッジの履歴だけを返す | 全文の読み取りは、未確認（ADR 0025） |
| `append_note` | `note_id`、`text`（2000 字まで。案） | `queued` / `written` / `device_offline_queued` と、書き込みの ID | 書き込みの ID は、Muse が作る。重複は、W2 で返す |
| `get_write_status` | `write_id` | 書き込みの状態（`checking` / `queued` / `delivering` / `written` / `failed` / `cancelled`）と、理由 | 終わった書き込みは、24 時間・16 件（案）まで、聞ける |

- ない道具: 削除、既存の字の書き換え、許可されていないノートの読み書き、ノートの一覧の全部、設定の変更、許可の変更、コマンドの実行。**許可は、MCP からは変えられない**（ADR 0022 の T3 と同じ）。
- 道具の説明には、「許可されたノートだけ」「書く前に、利用者に確認すること」を、明記する。

## フレーム（ブリッジ→プラグイン。案）

| フレーム | 送り手→受け手 | 内容 |
|---|---|---|
| `museReady` | プラグイン→ブリッジ | 開いている許可ノートで配送を受ける準備ができた合図（ノート ID）。ブリッジは、そのノートのキューの先頭の書き込みがあれば `museWrite` を送る。なければ何も送らない |
| `museWrite` | ブリッジ→プラグイン | 書き込みの ID・ノート ID・文章。プラグインは、書き込みの列に並べる（ADR 0014 P5） |
| `museWriteLayout` | プラグイン→ブリッジ | 書き込みの ID・追記の配置（`LayoutParams`）。ブリッジは `valid_layout` で検査し、文章を描いて `line`・`done` を流す |
| `museWriteAck` | プラグイン→ブリッジ | 書き込みが終わった、または失敗した。理由つき |
| `museWriteCancel` | ブリッジ→プラグイン | 書き込みの取り消し。書いた分は残す |

- フレームの検証は、`docs/spec/interfaces.md` の台帳 I39（`museWrite` / `museWriteCancel` / `museWriteAck`）と I43（`museReady` / `museWriteLayout` / 配送の `line`・`done`）にある。検証に通らないフレームは、接続を止めて失敗にする（I5 と同じ）。
- 配送は、設定画面の接続の上で動く。プラグインには常駐の接続がないため、`museReady` は設定画面（`plugin/src/ui/SettingsScreen.tsx`）が接続したときに送り、配送もその接続の上で行う。設定画面を閉じると接続が閉じ、配送中の書き込みは止まり（書いた分は残し）、ブリッジは W6 でキューに戻す。設定画面を開き直すと、許可されたノートが開いていれば、また `museReady` が送られる。常駐・バックグラウンドで勝手に配送する仕組みは、この版の範囲外である。
- 配送の配置は、ラッソの回答の仕組みを流用する。字の大きさ・配置は `answerLayout` と同じ数式・同じ値（6% の余白、`charSize` は `width / 30` を 24〜96 に収める、`maxPages` は `1 + MAX_EXTRA_PAGES`（2）、続きのページは上の余白から）。既存の字を避ける設定は `freeLimit` と同じ組み合わせ（`readPage`＋`boxesOf`）。書き込みは `writeStrokesAt` で 15 ストロークずつ。`avoidOverwriting` がオフのときは、ページを読まず、新しいページを挿入して上の余白から書く（既存の字に重ねないための安全側の決め手。追記には、ラッソのような「下に書く」起点がないため）。
- プラグインが、書き込みをするときは、ラッソからの回答と、同じ書き込みの列を使うのが理想だが、この版ではまだ 1 つの列になっていない。AskFlow の書き込みの列は AskFlow インスタンスの私有で、MuseDelivery から直接共有できないため、最善の努力として、配送の前に回答が終わっているかを確認し、回答中なら最大 30 秒まで待ってから始め、待っても終わらなければ ack `ok=false`・理由 `busy` とする。真の共有キュー（AskFlow と MuseDelivery で 1 つの列）への統合は、残課題である。追記が、回答の字に重ならないように、既存の字を避ける設定は、そのまま効く。

## 記録（ログ）

- リレーとブリッジは、ノートの文章をログに記録しない。記録するのは、道具の名前・結果・時刻・大きさだけである。書き込みの ID・ノート ID は、記録してよい。ノート ID が、利用者のノートの名前を含む場合は、ハッシュにして記録する ❓。ただし、ブリッジは、キューに入った書き込みの文章を、再起動後も配送できるよう、設定ディレクトリ内の `muse-writes.json`（0600）にだけ保存する（2026-12-11 に決定）。リレーは、文章を保存しない（I5 のまま）。
- Muse の側の記録は、Muse のデータ管理の設定に従う。

## 決めること（❓）

1. キューの保持期間は、7 日でよいか。7 日たっても、端末がつながらなければ、Expired にする。
2. 書き込みの文章の長さは、2000 字まででよいか。
3. 終わった書き込みの保持は、24 時間・16 件でよいか。
4. ブリッジの再起動で、キューを、ディスクから読み戻すか。読み戻す場合、保存する場所と、形を決める。→ 決まった（2026-12-11）: 読み戻す。設定ディレクトリ内の `muse-writes.json`（0600）に、許可の一覧・キュー（ノートごとの先着順）・終わった書き込みを JSON で保存し、変更のたびに原子的に書き換える。壊れたファイルは、ログに理由を出して空から始める。
5. ノート ID は、安定したものか。ファイル名が変わる場合の扱いを、実機で確かめる。
6. `read_note` の範囲は、どこまでにするか。全文の読み取りが、SDK でできるか、実機で確かめる。
7. 許可の与え方は、プラグインの画面でよいか。Bridge App の画面は、一覧の確認と、全部止めるための画面でよいか。→ 決まった（2026-12-12）: プラグインの設定画面のトグルで与える（開いているノートだけ）。Bridge App は、一覧の確認と、全部止めるための画面のまま。プラグインは端末に保存できないので、一覧の保存はブリッジが行い、接続時の welcome でプラグインに知らせる。

## 履歴

- 2026-12-09: 初版。ADR 0025 の「状態遷移表を先に書く（ADR 0014）」のとおり、書き込み 1 件・許可・リレーの MCP の呼び出しの、3 つの表を書いた。実装・実機確認はこれから。
- 2026-12-11: W1–W12・P1・P3・P4 の現状を、骨格スライスで実装済みだった内容に合わせて更新。❓4 を決定し、キューと許可の一覧のディスクへの保存・読み戻し（`muse-writes.json`）を実装。`museWrite` / `museWriteAck` / `museWriteCancel` を台帳 I39 に、保存ファイルの検証を I40 に追加。
- 2026-12-12: プラグイン側の許可同期を実装。❓7 を決定（許可はプラグインの設定画面のトグルで与える）。`musePermissions` / `museWriteAck` の受け口と welcome の `musePermitted` を実装し、台帳に I41・I42 を追加。`frames.ts` での `museWrite` / `museWriteCancel` の検査も実装。実配送と全文読み取りは未実装のまま。
- 2026-12-12: プラグイン側の実配送を実装。W5・W6・W9・W10・W11 の現状を実装済みに更新（セッションの `museReady` / `museWriteLayout` の受け取り、`line`・`done` の送信、セッション終了時の W6、フォントがないときの ack 相当の失敗）。`museReady` / `museWriteLayout` の往復と、配送が設定画面の接続の上で動くこと、常駐リスナーは範囲外であることを明記し、台帳に I43 を追加。全文読み取り（`read_note` の full_text）は未実装のまま。真の共有キュー（AskFlow と MuseDelivery で 1 つの列）への統合は残課題。

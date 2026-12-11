# リレー MCP ゲートウェイ（2026-12-11、単体テストまで）

状態: ゲートウェイとブリッジ側の受け取りを実装し、単体テストまで。実機確認はこれから。Model API は実装対象外。PR は開いていない。

## 実装した範囲（ブランチ `feat/muse-relay-mcp`、元は `feat/muse-skeleton` の `c61bdc6`）

- `bridge/src/relmcp.rs`（新規）
  - `docs/spec/muse-write.md` の表 3（リレーの MCP 呼び出し 1 件）をそのままコード化し、テストが全マスを文書と突き合わせる（`table1` / `table2` と同じやり方）。
  - MCP ゲートウェイ（streamable HTTP、`POST /mcp`）。URL に部屋 ID を入れない。JSON-RPC 2.0：`initialize`（protocolVersion はクライアントの要求があればそれに応じ、なければ 2025-06-18 を返す。serverInfo の名前は `spellink-relay-mcp`）、`tools/list`、`tools/call`、`ping`、`notifications/initialized`（応答なし）。未知メソッドは method not found、引数不正は invalid params。`GET /mcp` は 405（SSE ストリームはこのスライスでは作らない）。
  - 認証：`Authorization: Bearer <MCPトークン>`。リレーはトークンそのものは保存せず、ハッシュ `hex(SHA256("spellink-mcp-v1:"+token))`（64 hex 文字、全文）だけを部屋に結びつけて保存する（`room_id` と同じ考え方）。ハッシュが登録されていない、または回数制限（トークンハッシュごとに 1 分あたり 60 回、提案値 ❓。`relay.rs` の `Limiter` を再利用）を超えたら、文章をブリッジに渡さず failed（`unauthorized` / `rate_limited`、R3）。
  - トークンの登録：ブリッジが制御接続で `{"type":"mcp_token","token_hash":"..."}` を送ったら、リレーはそのハッシュをその制御接続の部屋に結びつける（再登録で置き換え）。テストや運営用に、ハッシュを直接登録する公開メソッド（`register_mcp_token_hash` / `McpGateway::register_token_hash`）も用意した。
  - 道具は 4 つだけ：`list_permitted_notes` / `read_note` / `append_note` / `get_write_status`。削除、既存の字の書き換え、未許可ノートへのアクセス、ノート一覧の全部、設定・許可の変更、コマンド実行は受け付けない。ゲートウェイ側でも道具名の allowlist と引数の形（`note_id` / `write_id` は `musewrite::valid_id`、`text` は空でなく 2000 字まで、`read_note` の `max_chars` は 1〜8000）を検証し、通らないものはブリッジに渡さない。道具の説明文には「許可されたノートだけ」「書く前に利用者に確認すること」を明記した。
- `bridge/src/relay.rs`
  - `Ctrl` に `McpCall` を追加。制御接続の受信で `mcp_token` の登録と `mcp_result` の相関（`call_id` で待っている呼び出しに渡す）を処理する。
  - `POST /mcp` をルーターに追加。`call_bridge_mcp` が制御接続に `{"type":"mcp","id":<call_id>,"tool":...,"arguments":{...}}` を送り、10 秒で返事がなければ `bridge_timeout`（R5）、ブリッジがつながっていなければ `bridge_offline`（R4）にする。リレーは文章を預かってキューに入れない。ブリッジのエラーはそのまま Muse に返す（R6）。ブリッジが返事をしたらその返事を Muse に返す（R7）。`call_id` はリレーが作る乱数（hex 32 文字）。
- `bridge/src/connector.rs`・`bridge/src/app.rs`（ブリッジ側の受け取り）
  - `connector.rs` で `{"type":"mcp",...}` の制御メッセージを受け取れるようにし、`relmcp.rs` の純粋関数 `dispatch`（`MuseWriteService` への呼び出し：`list_permitted_notes` / `read_note`（ブリッジ履歴のみ）/ `append_note` / `get_write_status`、未知の道具や未許可はエラー）を実装してテストした。
  - `app.rs` で共有の `MuseWriteService` インスタンスを作り（履歴はラッソの ask と同じ `history::Store` を `NoteHistory` として共有）、`connector::connect_with_mcp` に渡す配線をした。トークンハッシュの送信は `None` のまま：Bridge App のトークン発行画面は別スライスで、config に新しい秘密を増やしていない。したがって現状、リレーにハッシュが登録される経路はなく、MCP 呼び出しはリレーで `unauthorized` になる。登録送信の仕組み（`mcp_token_frame` の送信）は `connect_once` にある。
  - 許可は既定で全部オフのまま（プラグインからの許可一覧の同期は別スライス）。そのため実機でも、許可が同期されるまではブリッジ側で `not_permitted` になる。

## ログ・保存

- リレーはノートの文章を記録しない・保存しない。記録するのは道具の名前・結果・時刻・大きさだけ（`relmcp::log_line`、テストで固定）。ノート ID が名前を含む場合はハッシュ（SHA256 の先頭 16 hex 文字）にして記録する（仕様の ❓ として明記）。
- Muse 側からの書き込みは、許可されたノートだけの例外であること、ラッソからの ask はこれまでどおり暗号化のままであることを、`relmcp.rs` の冒頭コメントとこのノートに明記する。`muse-write.md` の R1–R7 の「現状」欄は、実装済みになったものとして更新した。ADR 0025 自体の状態は Proposed のまま変えていない。

## テスト

`cargo test -p spellink-bridge --lib` で、表 3 の全マス、認可（正しいトークン／間違ったトークン／トークンなし／回数制限）、未許可・不正な道具・不正な引数の拒否（ブリッジに渡らないこと）、ブリッジオフライン・タイムアウト・エラー、文章がログ・保存に出ないこと、重複 `write_id` の `append_note` は既存結果を返すこと、JSON-RPC の `initialize` / `tools/list` / `tools/call` の往復（ブリッジ呼び出しを偽物に差し替えて）、`GET /mcp` の 405、axum の Router に対するテストを確かめる。

## 未検証・未実装（実機で確かめること）

- Muse のカスタムコネクタからの実際の接続（公開 MCP サーバーへの Bearer 接続、道具呼び出しごとの承認の扱い）。テスト用の MCP サーバーとしては未確認。
- ブリッジ側の新しいメッセージ種別（`mcp` / `mcp_result` / `mcp_token`）の受け取りの実機確認。制御接続での往復は単体テストの範囲では、リレーの Router テスト（ブリッジなし）とブリッジ側の `dispatch` のテストに分かれており、実物のリレーとブリッジをつないだ往復は未確認。
- プラグイン側の実配送（`museWrite` フレームの先）と、プラグインの許可トグル・全文読み取り。
- Bridge App のトークン発行画面（MCP トークンの発行・失効・回転、許可されたノートの一覧、全部止める画面）。トークンがないと、現状の配線ではリレーにハッシュが登録されず、MCP 呼び出しは届かない。
- 許可一覧とキューのディスクへの保存・読み戻し（再起動で失われる。仕様の注 h と同じ）。
- `read_note` の `max_chars` の上限 8000 と回数制限 60 回/分は提案値（❓）。`list_permitted_notes` の返り値はノート ID のみで、見出し・最終更新は骨格のサービスが持っていないため出していない。
- `initialize` でクライアントの要求する protocolVersion に応じる挙動は、実物の Muse クライアントでの確認がまだ。

# Muse 対応の骨格（2026-12-11、単体テストまで）

状態: 骨格のみ。実機確認はこれから。Model API は実装対象外。

## 実装した範囲（ブランチ `feat/muse-skeleton`）

- Muse Code プロバイダ: `bridge/src/provider/musecode.rs`
  - 未改変の `muse` バイナリを `muse exec "<prompt>" --json [--model <id>]` で起動するだけ。
    ブリッジは認証情報に触れない。道具は使わせない（第 1 段階）。承認・サンドボックスを
    切る旗は渡さない。空の専用作業ディレクトリで動かす。
  - 設定: `provider.kind: "muse-code"`、`model`、`executable`（既定 `muse`）。
    既存の `claude-code` の既定は変えていない。
- Muse からの書き込みのブリッジ側: `bridge/src/musewrite.rs`
  - `docs/spec/muse-write.md` の表 1（書き込み 1 件）と表 2（ノートごとの許可）を
    そのままコード化し、テストが全マスを文書と突き合わせる。
  - 道具はブリッジ側の検証・キュー受け付けまで: `list_permitted_notes` /
    `read_note`（ブリッジ履歴のみ）/ `append_note` / `get_write_status`。
    プラグインへの実配送は `museWrite` フレームの骨格だけ。
  - 不変条件 I1–I6 を守る。文章はメモリ内のキューにだけ持ち、ログ・状態値には
    道具名・結果・時刻・長さだけを出す。
  - 値（文章 2000 字、キュー 7 日、終端保持 24 時間・16 件、リレー待ち 10 秒、
    試行 3 回）は仕様の提案値として定数化してある。決まった値ではない。

## 未検証・未実装（実機で確かめること）

- Muse Code の CLI 挙動そのもの。`muse --help` / `muse exec --help` は実機で
  未確認で、システムプロンプトの渡し方（この骨格では質問文の先頭に置く暫定形）、
  JSONL の実際の形、Contributor mode の既定は二次資料のまま。実機で確かめて、
  `musecode.rs` の `UNVERIFIED` の注を消すこと。
- リレー MCP ゲートウェイ、プラグインの許可トグル・全文読み取り・実配送、
  Bridge App の画面（MCP トークン発行・許可一覧・全部止める）はこのスライスでは
  やっていない。
- 許可一覧とキューはメモリのみ。ブリッジの再起動で失われる（仕様の注 h と同じ）。
  ディスクへの保存・読み戻しは未決定。
- `docs/spec/interfaces.md` の台帳への `museWrite` / `museWriteAck` /
  `museWriteCancel` の追加はまだ。

## テスト

`cargo test -p spellink-bridge --lib` で、プロバイダ（コマンド組み立て・
出力パース・エラー種別・取り消し）と状態機械（表 1・表 2 の全マス、重複 ID、
未許可拒否、FIFO、期限切れ・取り消し、キルスイッチ、トークン回転、終端掃除）
を確かめる。実機のテストは利用者が行う。

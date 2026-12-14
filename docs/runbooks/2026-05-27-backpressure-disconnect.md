# backpressure による client 切断時の確認手順

> Status: Active
> Date: 2026-05-27
> Related: [DR-0008](../decisions/DR-0008-protocol-design.md) §8.2 (client buffer)

## 症状

- attach 中の client が次の文言を stderr に出して終わる (exit code 9):
  `hyoui: daemon が出力 buffer 超過で client を切断しました (suspend 中の出力過多等)`
- 切れるのは送信 queue が上限を超えた client だけで、同じ session の他の client と daemon・子は動き続ける (= client ごとの送信 queue の上限が発火した)
- 出力の多い子 (`yes` や巨大なログを吐くもの) を抱えた session で起きやすい

## 仕組み

daemon は子の出力を client ごとの送信 queue に積み、client が socket を読んだ分だけ減らす。queue に書き残しがある client に次の frame を積むと上限 (client 1 つあたり 8 MiB、`DaemonConfig` の既定値) を超える時は、その frame を積まず、その client に `backpressure.disconnect` の error を送って切断する。読み遅れた 1 つの client の queue が際限なく伸びるのを防ぐためで、切断の判定は client ごとに行い、他の client と子には影響しない。

- 上限は client 1 つの送信 queue に対するもので、daemon が持つ queue の合計に対する上限ではない
- 上限は CLI の option でも config でも変えられない
- 次の frame は上限の判定の外で積む (どれも 1 つの queue が上限を超えうる):
  - queue が空の時の 1 frame (上限より大きい frame でも積む)
  - attach した直後の最初の redraw (handshake の応答の後に、判定をせずに積む。大きさは画面の大きさで決まる)
  - 切断を決めた時に積む `backpressure.disconnect` の error frame
- 切断が決まった client は、queue の残りを書き切るか 500 ms が過ぎるまで、queue を持ったまま残る。この切断処理中の client は attach 中の client とは別に数え、64 まで持つ (超えた分は queue の残りを捨ててその場で close する)
- 新しい接続を受け付けるのは、attach 中の client が 64 未満で、handshake 中の接続が 16 未満の時だけ。handshake が終わって attach 中に加える時には数を確かめ直さないので、64 は attach 中の client の数の厳密な上限ではない
- 同じ出力を複数の client に配る時は、bytes を共有して配る (client の数だけ写しを作らない)

## 切り分け

1. 切られた client が socket を読み止めていなかったか:
   - attach client を Ctrl+Z で suspend している間は、その client は socket を読まない。suspend 中に子が 8 MiB を超えて出力すると切られる
   - attach の出力を pipe で別のプロセスに渡していて、その先が詰まっていないか (pipe の先が読まないと client も socket を読めない)
   - client のプロセスが止まっていないか (`ps -o pid,stat,command -p <client_pid>` の STAT が `T` なら停止中)
2. 子の出力量が想定どおりか (`hyoui tail <session> --last-bytes=N` で直近の出力を見る)

## 対処

1. **即時**: 切断された client で attach し直す (daemon と子は動き続けている。attach すると画面は daemon の screen state から復元される)
2. **suspend 中に切られる時**: 出力の多い子を見ている client は suspend したまま置かず、`fg` で戻して socket の読み取りを再開させるか、切られたら attach し直す前提で使う。`hyoui detach <session>` は、その session に attach している client を **全部** 切る (自分の client だけを切る指定は持たない。daemon と子は動き続ける)。同じ session をほかの client でも見ている時は使わない
3. **pipe の先が詰まる時**: 読む側を速くする、または読む側を別 thread にして socket の読み取りを止めない

## 予防

- attach する client は **常に socket を drain する**設計にする (= 自前で read を止めない。止める場合は backpressure で切られる前提で作る)
- 巨大な出力を吐く子は hyoui で wrap しない (出力は直接ファイルにリダイレクトする)

## 関連

- [DR-0008](../decisions/DR-0008-protocol-design.md) §8.2 — client_buffer_bytes の既定値の根拠と framing
- `crates/hyoui/src/daemon/broadcast.rs` — `enqueue_for_client` (上限の判定)、`enqueue_ignoring_limit` (最初の redraw)、`send_backpressure_error` (切断理由の通知)、`MAX_CLIENTS_PER_DAEMON`、`MAX_CLOSING_CLIENTS` / `CLOSE_FLUSH_TIMEOUT` (切断処理中の client)
- `crates/hyoui/src/daemon/accept.rs` — `MAX_PENDING_HANDSHAKES` (handshake 中の接続の上限)
- `crates/hyoui/src/daemon/config.rs` — `client_buffer_bytes` の既定値 (8 MiB)

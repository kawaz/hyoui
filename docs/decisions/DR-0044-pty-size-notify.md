# DR-0044: PTY の寸法を attach 中の client へ届ける (`handshake.response` の `window-size`、daemon の `resize.notify`、web の `resize.info`)

- Status: ✅ 実装済 (2026-11-12)。kawaz の要件 (2026-11-12。leader でない client では縦横の寸法を中身に合わせ、描画を一切崩さない) を満たす手段として決めた。kawaz の事後確認待ち
- Date: 2026-11-12
- Related: DR-0008 (protocol、cap 命名規約 §3.4、broadcast と順序 §8), DR-0013 (screen state 正本化。attach 復元の redraw は screen state の寸法で組む), DR-0014 (介入 self-check), DR-0033 (leader と `leader.request`。message を 1 つ足した前例), DR-0035 (web 契約と世代 version), DR-0039 決定 6 (非 leader の pane は cols/rows を変えず content-fit で縮小する)

## Context

### 現状

web の session ページは xterm.js の grid (cols × rows) を持つが、ブラウザには PTY の寸法を知る手段が無い。

- `handshake.response` に寸法が無い。gateway は handshake で得た情報を `hello` / `attach.info` に写すが、寸法は元から無い
- `status.response` にも寸法が無い
- leader が resize しても、他の client への通知が無い。leader は自分の外側端末の寸法を送るだけで、その結果を他者が知る経路は無い

このため leader でないブラウザは 80x24 の grid のまま別寸法の PTY の出力を描き、行溢れで画面が崩れる。

### 要件

kawaz の要件 (2026-11-12): leader でない client では、縦横の寸法は中身 (PTY) の寸法を優先し、描画は一切崩さない。xterm の行溢れなどによる画面の不具合は決して起こさない。DR-0039 決定 6 の「leader より小さい pane は cols/rows を変えず、その縦横比の矩形を pane に収まるよう丸ごと縮小する」も、非 leader が leader の cols/rows を知っていることが前提になっている。

非 leader が満たすべきことは 2 つある:

1. 接続した時点で PTY の寸法を知り、最初の画面 (attach 復元の redraw) をその寸法の grid で描ける
2. 寸法が変わったら、変わった後の出力を描く前に grid を変えられる

### 既存の手段では代替できない理由

- **接続時点の寸法**: `screen.snapshot.request` (cap `state-snapshot-v1`) の `window-size` を引けば分かるが、それは handshake とは別の往復で、その間に handshake 直後の redraw と子の出力が届く。redraw をどの寸法で描くかが決まらないまま bytes を受けることになる
- **変化**: 変化を知る経路が無い。snapshot を定期的に引く方法は、引くまでの間の出力を古い grid で描くので「一切崩さない」を満たせない (決定の順序保証が要るのはこのため)
- **出力からの推定**: 子の出力 bytes から寸法は分からない (行の長さは子の都合で、寸法を名乗る escape も子が出すとは限らない)

## Decision

既存の「handshake に接続時点の状態を載せ、変化は notify で配る」前例 (`child-stopped` と `session.child.stopped.notify`、`leader` と `leader.notify`) に合わせる。子 process には一切触れない、観測の通知である。

### 1. `handshake.response` に `window-size` を足す

```cbor
{
  "kind": "handshake.response",
  ...,
  "window-size": { "rows": <uint>, "cols": <uint> }
}
```

- 任意 field。載せない daemon からの応答は serde default で `None` になり、受ける側は「不明」と扱う。`None` の時は送る側も key を出さない (= 受ける側の判定は欠落の 1 通りで済む)
- 型は `screen.snapshot.response` の `window-size` と同じ `WindowSize { rows, cols }`。同じ概念 (session の画面寸法) に同じ名前と型を使う
- 値は **daemon の screen state の寸法**。daemon が PTY に最後に設定した寸法と同じで、handshake の直後に積む attach 復元の redraw もこの寸法で組まれる。受けた側はこの寸法の grid で redraw を描けば崩れない
- handshake の値は、handshake を完了させる時点 (serve loop の中) の screen state から取る。handshake の処理中に leader の resize が起きても、取りこぼしは無い: 完了前の resize は完了時点の値に入っており、完了後の resize は次の `resize.notify` で届く (完了した client は通知の配り先に入っている)

### 2. `resize.notify` (daemon → client)

```cbor
{ "kind": "resize.notify", "cols": <uint>, "rows": <uint> }
```

- **送る時**: leader の `resize` が適用されて、screen state の寸法が変わった時。寸法が変わらない `resize` (leader が同じ寸法を送り直した、CLI の leader は WINCH のたびに送る) では送らない
- **値**: daemon が適用した後の寸法 (= `resize` の値を daemon の上下限 `normalize_size` で丸めたもの)。leader が送った値そのものではない
- **配り先**: cap `resize-notify-v1` を negotiate した、attach 中の全 client。mode (rw / ro / rw-no-leader) で絞らず、**leader 自身も含める**
  - 主な受け手は自分では resize できない非 leader (ro を含む)
  - leader に送るのは、丸めた後の寸法 (要求と違いうる) を leader も知る必要があるため。web の leader の pane も「`resize.info` = 今の PTY の寸法」の 1 経路で grid を決められる
  - 配り方は `leader.notify` と同じ broadcast の考え方で、one-shot の CLI (status / lock / screen dump 等) にも既定の cap 集合なら届く。それらの応答待ちは `ControlMessage::is_unsolicited_notification` で通知を読み飛ばすので壊れない (決定 3)
- **順序の保証**: 同じ接続の上では、この通知は「寸法が変わった後に子が出す出力」より前に届く。根拠は daemon の処理順で、通知を各 client の送信 queue に積むのは TIOCSWINSZ の直後 (同じ処理の中) であり、子が SIGWINCH を受けて出す出力は TIOCSWINSZ より後に PTY から読んで積まれる。送信 queue は client ごとの FIFO で、socket は stream なので、積んだ順に届く (DR-0008 §8.1)
- **順序の保証の外**: TIOCSWINSZ より前に子が出していて、daemon がまだ PTY から読んでいなかった出力は、通知の後ろに並ぶ。これは古い寸法を前提に書かれた出力を新しい grid で描くことになるが、実端末でも resize の瞬間に画面へ届いていない出力は新しい寸法で描かれるので、同じ振る舞いである。daemon がこれを並べ替えることはしない (= 出力 bytes を daemon の裁量で保留・並べ替えない、DR-0014 の透過原則)
- **送信 queue が溢れた client**: 通知を積めなかった client は切る (DR-0008 §8.2 の backpressure 切断と同じ扱い)。通知を受け取らないまま残すと、その client は以後の出力を古い grid で描き続けるため
- 非 leader の `resize` は従来どおり `mode.not-leader` で拒否し、寸法を変えず、通知も出さない

### 3. cap `resize-notify-v1`

DR-0008 §3.4 の命名規約 (`noun-vN`) に従い `resize-notify-v1` を新設し、`MVP_CAPS` に足す。

- daemon は cap を negotiate した client にだけ `resize.notify` を送る (`broadcast_control_with_cap`)。cap を持たない旧 client は未知 kind を受けないので壊れない
- 新 client → 旧 daemon: intersect でこの cap が落ち、`handshake.response` に `window-size` も無い。client は寸法を「不明」と扱う
- CLI の attach client も既定の cap 集合で受けるが、何もしない。外側端末の寸法は利用者と terminal emulator が決めるもので、client が変えられないため。leader であっても通知に反応して `resize` を送り返さない (送り返すと、daemon が丸めた寸法と外側端末の寸法が食い違う時に `resize` と通知が往復し続ける)
- 応答を 1 つ待つ client が途中の通知を読み飛ばす判定 (`is_unsolicited_notification`) に `resize.notify` を入れる。入れないと、one-shot の client が leader の resize と重なった時に「想定外の応答」で失敗する

### 4. web gateway (WS) への写し方

WS の text frame (gateway → browser) に 1 種類足す:

```jsonc
{ "kind": "resize.info", "cols": 120, "rows": 40 }
```

browser から見ると、`resize.info` = 「PTY の今の寸法」で、**接続直後と寸法が変わるたびに届く**の 1 種類になる。

kind 名は web 契約の命名規約 (`contract.rs`: 応答は `<noun>.result`、通知は `<noun>.info`) に従う。`attach.info` と同じ「接続直後と変化のたびに今の状態を送る」frame であり、browser → gateway の `resize`、その応答の `resize.result` と同じ系列に並ぶ。daemon 側の `resize.notify` は daemon の命名 (`leader.notify` / `session.exit.notify`) に従っており、gateway が境界で名前を写し替える。

- **接続直後**: `hello` → `attach.info` → `resize.info` (handshake の `window-size`) の順に送り、その後に attach 復元の画面 (最初の binary frame) が届く。daemon が `window-size` を載せなかった時は接続直後の frame を送らない (寸法をでっち上げると、browser は実際と違う寸法を PTY の寸法として信じてしまう)
- **変化**: daemon の `resize.notify` を同じ寸法の `resize.info` にして送る。daemon の control message を読む箇所 (bridge の通常の読み取り、`resize` の StatusResponse 待ち、`leader.request` の待ち) はすべて 1 つの関数 (`forward_daemon_notification`) を通し、どの箇所で受けても落とさない。読む箇所は読んだ順に binary と text を browser へ送るので、決定 2 の順序は browser まで保たれる
- **leader の browser**: 自分の `resize` の結果としても `resize.info` が届く (寸法が変わった時)。`resize.result` より前に届く
- **入力の ack 待ちの間に届いた frame**: bridge は入力 (binary) を daemon へ送るたびに raw_ack を同期で待ち、その間に届いた frame を connection の内側に溜める。その frame は socket の readiness に現れないので、bridge は溜まっている間は poll で待たずに取り出す (`ClientConnection::has_buffered_frames`)。待つと、次の出力が来るまで通知が browser に届かない
- browser が追従できるかは `hello.caps` に `resize-notify-v1` があるかで分かる (DR-0035 決定 4 の cap 透過)
- **世代 version (`WEB_PROTOCOL_VERSION`) は上げない**。DR-0035 決定 3 の上げる条件は「kind / field の削除と意味変更」で、今回は kind の追加だけである。古いページは未知の kind を受けても描画に使わないだけで、「話せない」ではない

### 5. 扱わないこと (境界)

- **子が自分で変えた寸法**: 子が slave 側で TIOCSWINSZ を呼ぶ (`stty cols 100` 等) と PTY の寸法は変わるが、daemon はそれを知らない (screen state も追従しない)。通知はしない。知るには PTY を定期的に問い合わせる必要があり、それは観測のための polling になる。daemon が設定した寸法だけを扱うのは、screen state (DR-0013 の正本) と同じ範囲である
- **`status.response` への寸法の追加**: しない。status は CLI / list 向けの一回きりの問い合わせで、寸法を知りたい client は attach (handshake) で得られ、道具からは `screen.snapshot` の `window-size` で引ける。status に足しても、変化を知る経路にはならない
- **CLI の attach client が寸法を使うこと**: しない (決定 3)
- **寸法以外の状態の通知**: 本 DR の範囲外

## 介入 self-check (DR-0014)

- **既存 DR で justify されているか**: 寸法は DR-0008 §2.3 の `resize` と DR-0013 の screen state が既に扱っている事実で、本 DR はそれを client へ知らせる経路を足すだけである。必要性は Context の kawaz 要件と DR-0039 決定 6 の前提から来る
- **透過原則との関係**: 子 process・PTY・bytes のどれにも触れない。daemon → client の通知を 1 つ足すだけで、子から見える変化は無い (TIOCSWINSZ は既存の `resize` がこれまでどおり行う)
- **最小介入か**: 新 message 1 個 (`resize.notify`)、handshake の任意 field 1 個、cap 1 個。web 側は text frame 1 種類 (`resize.info`) で、接続直後と変化を同じ kind で表す。daemon の state は増やさない (寸法は screen state が既に持っている)
- **標準機能の再発明ではないか**: SIGWINCH は「自分の制御端末の寸法が変わった」ことを前景の process group に知らせる kernel の仕組みで、PTY の外にいる別の client へ寸法を伝える手段ではない。複数 client が 1 つの PTY を見る構成は hyoui 固有で、kernel / PTY / shell に対応物は無い
- **新 message / cap の必然性**: 旧 client は未知 kind を decode error にするので、送ってよいかを cap negotiation で判定する必要がある (決定 3)。handshake の field は任意 field の追加で、cap を要さない (DR-0008 §3.2 の ignore unknown)
- **partial state を破棄する介入か**: 該当しない。出力 bytes を保留・並べ替え・破棄しない (決定 2 の「順序の保証の外」)
- **未実装の既存 DR**: DR-0028 §3 の upgrade 復帰での screen state 再構築に、寸法の出どころが抜けていた (旧 daemon の起動時の寸法で作られ、resize 後の寸法が失われる)。既存 session を本 DR に対応させる手段が upgrade なので、その直後に handshake の `window-size` が実際の PTY と食い違うと、本 DR の目的がまさにその場面で破れる。実装漏れの修復として、引き継いだ master から TIOCGWINSZ で実寸を読んで screen state を作る形にし、DR-0028 §3 に寸法の出どころを書いた

## Rejected alternatives

### 定期 polling (browser / gateway が snapshot の `window-size` を周期的に引く)

引くまでの間に届いた出力を古い grid で描くので、「描画は一切崩さない」を満たせない。周期を短くしても間隔はゼロにならず、間隔の長さで崩れる確率が決まるだけになる。加えて、変化が無い間も問い合わせが流れ続ける。

### 接続のたびに `screen.snapshot` の `window-size` を引く (接続時点の寸法だけを別往復で得る)

handshake とは別の往復で、その間に handshake 直後の redraw と子の出力が届く。redraw をどの寸法で描くかが決まらないまま bytes を受けることになる。handshake に載せれば、redraw より前に寸法が確定する。変化の経路にもならない。

### `attach.info` (web) に寸法を混ぜる

`attach.info` は「この接続の役割」(mode / leader) で、変わる契機は `leader.notify` / `mode.change` である。寸法は「session の PTY」の状態で、変わる契機は leader の resize である。1 つの frame に混ぜると、寸法が変わるたびに役割の表示も送り直し、役割が変わるたびに寸法も送り直すことになり、browser はどちらが変わったのかを差分で判定しなければならない。持ち主が違う状態は別の frame にする。daemon 側にも変化の通知は要るので、gateway の frame を混ぜても daemon の message は減らない。

### 非 leader にだけ通知する

leader も丸めた後の寸法を知る必要があり (決定 2)、web の leader の pane も同じ経路で grid を決めたい。受け手の役割で配り分けると、browser は「自分が leader の間は要求した値、そうでない間は通知の値」と役割ごとに寸法の出どころを切り替えることになり、leader が移るたびに切り替えの境目を扱う必要が出る。全 client に同じ事実を送り、使うかどうかは受け手が決める。

### `status.response` に寸法を足す

決定 5 のとおり。変化を知る経路にならず、接続時点の値なら handshake で足りる。

### resize のたびに daemon が全 client へ画面全体の redraw を送る

寸法そのものは伝わらず、browser は grid の寸法をやはり知らない。加えて、子の出力ではない bytes を daemon の裁量で出力の流れに差し込むことになり、介入が大きい。

## Implementation

- protocol: `crates/hyoui/src/protocol/messages/control.rs` (`ResizeNotify`)、`messages/handshake.rs` (`HandshakeResponse.window_size`)、`messages/mod.rs` (`ControlMessage::ResizeNotify`、`is_unsolicited_notification`)、`protocol/caps.rs` (`resize-notify-v1`)
- daemon: `crates/hyoui/src/daemon/accept.rs` (handshake に screen state の寸法を載せる)、`daemon/control.rs` の `handle_resize` (寸法が変わった時に cap 持ちへ broadcast、溢れた client を切る)
- client: `crates/hyoui/src/client/attach.rs` (attach は `resize.notify` を読み捨てる、`has_buffered_frames`)
- web: `crates/hyoui-web/src/contract.rs` (`ServerFrame::ResizeInfo`)、`crates/hyoui-web/src/ws_attach.rs` (接続直後の送出、`forward_daemon_notification`、溜まった frame の取り出し)
- test: wire の形と任意 field (`messages/mod.rs`)、handshake の寸法 (`daemon/accept.rs`)、配り先・丸め・同寸法・非 leader・溢れ (`daemon/control.rs`)、実 PTY での順序 (`daemon/session.rs` の `serve_resize_notify_precedes_post_resize_output_on_each_connection`)、attach が読み捨てて出力を流し続けること (`client/attach.rs`)、web frame `resize.info` の golden (`contract.rs`)、bridge の接続直後・変化・StatusResponse 待ち・leader 待ち・入力の ack 待ちの各経路 (`ws_attach.rs`)

## 関連

- DR-0008 — protocol (cap 命名規約 §3.4、未知 field の扱い §3.2、順序と backpressure §8)
- DR-0013 — screen state 正本化 (handshake の寸法と redraw の寸法が同じ理由)
- DR-0033 — `leader.request` (message を 1 つ足した前例、leader の意味論)
- DR-0035 — web 契約と世代 version (決定 3 の上げる条件、決定 4 の cap 透過)
- DR-0039 決定 6 — 非 leader の pane の content-fit (本 DR の寸法を使う側)

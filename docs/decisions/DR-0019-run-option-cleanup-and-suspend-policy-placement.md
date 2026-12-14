# DR-0019: run オプション棚卸しと suspend policy の配置 — `--mode` preset 廃止、auto-resume の daemon 配線

- Status: Active。§5 (pipe-through、`--stdin-eof`、EOT の送出、2026-10-05 の注記と `--detached` への拡張) は [DR-0042](./DR-0042-non-tty-stdin-is-the-childs-fd.md) が置き換える。§5 以外は有効
- Date: 2026-06-11
- Related: DR-0001 (jobcontrol 2 軸 — 本 DR で preset 表を partially supersede), DR-0005 (思想 — pipe-through の透過性回復を justify), DR-0006 (CLI ground rules — `--exclusive` / `--detach-others` の原典), DR-0014 (検証主義 — silent no-op 禁止の根拠), DR-0015 (run = fork + exec attach — 軸 2 廃止、§2.2 の policy 配置を本 DR で変更), DR-0017 (notify-only default + AutoResume opt-in 温存 — 本 DR がその唯一実現可能な配置を確定), DR-0030 (§3 の client 側配置却下の射程を「無人時の policy」に限定 — 有人時は client 側 resume が担う)
- Origin: docs/findings/2026-06-11-signal-suspend-interaction-audit.md (2 系統監査の正本)

## Context

kawaz ドッグフーディング初日 (2026-06-11) に `hyoui run --mode=headless -- claude` が
no-op であることが発覚した (= parse されるが消費箇所ゼロ)。
これを発端に独立した 2 系統の監査で signal / suspend 相互作用と run/attach
オプションの配線を静的監査した
(正本: [docs/findings/2026-06-11-signal-suspend-interaction-audit.md](../findings/2026-06-11-signal-suspend-interaction-audit.md))。
判明した構造問題:

- **`run --mode=interactive|headless` は「配線漏れ」ではなく「配線すべき仕様が現存しない」**。
  DR-0001 の preset 表は 軸 1 (= on-child-suspend) と 軸 2 (= on-parent-suspend) の
  default 切替だったが、軸 2 は [DR-0015](./DR-0015-run-as-fork-plus-attach.md) §2.3 で廃止、軸 1 の default は [DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) 柱 2
  で notify-only に統一済。preset の参照先が両方消滅し、中身が空になっている。
- **`run --on-child-suspend=follow|auto-resume` は到達不能**。exec attach に伝搬されず、
  HandshakeRequest に field も無く、client は follow をハードコードしている。
  [DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) が「`OnChildSuspend::AutoResume` は opt-in 設定として残してよい」と
  明記したにも関わらず、AutoResume を発動できる経路が 1 つも無い。
- **`run --timeout` / `--idle-timeout` は DaemonConfig に field すら無い** no-op。
  一方 `--until` は DaemonizeInit → DaemonConfig → UntilWatcher で配線済 (= daemon 側
  終了条件の唯一の正しい先例)。
- **pipe-through が未配線**。`echo "1+2" | hyoui run -- bc` は stdin EOF で client が
  切断するだけで bc が daemon 配下に残る。`StdinEofAction::SendEof` は実装済だが
  production call site ゼロの dead code。
- **`attach --exclusive` / `--detach-others` は dead field** (= wire に乗るが daemon 側に
  読むコード無し)、**`--on-parent-suspend` は help 残骸** (= parser から削除済なのに
  usage に記載が残り、指定するとエラーになるオプションが help に載っている)。

silent no-op の放置は「公開機能が動かない」だけでなく、[DR-0014](./DR-0014-transparency-and-empirical-verification.md) の B 方向チェック
(設計 → 実装エビデンス確認) 違反の温床になる。本 DR で run/attach オプションの
棚卸しと、suspend policy / 終了条件 / stdin EOF の「発動者の配置」を確定する。

## Decision

### 1. `run --mode=interactive|headless` を削除する (= `pub enum Mode` ごと)

[DR-0001](./DR-0001-bgfg-jobcontrol-two-axis.md) の preset 表 (= interactive: follow + transparent / headless: auto-resume +
decouple) を **partially supersede** し、`--mode` flag と `Mode` enum を削除する。

理由:

- preset が切り替えていた 2 軸のうち、軸 2 は [DR-0015](./DR-0015-run-as-fork-plus-attach.md) §2.3 で廃止済、軸 1 の default
  は [DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) 柱 2 で notify-only に統一済。**preset の中身が空** (= 切り替える対象が無い)。
- 「headless = attach しない / 仮想サイズ」の再定義も不採用。
  attach しない起動は `--detached` の責務、仮想画面サイズは `--size` / `--cols` / `--rows`、
  suspend policy は `--on-child-suspend` (§3)、pipe 入力は `--stdin-eof` (§5) と、
  **全て直交フラグで表現可能**。preset enum を温存すると直交フラグとの優先順位 matrix
  を背負うだけで益が無い。
- 副次効果: `attach --mode=rw|ro|rw-no-leader` / kill・lock 系の `--mode` (`LockMode`) と
  「mode」の多重定義が解消される (= `--mode` は今後 attach の rw/ro 系統のみ)。

### 2. follow はオプション化しない (= client ローカルのハードコード維持)

「子の stop に追従して attach client 自身も SIGSTOP し、外側 shell に制御を返す」
follow 挙動は、**attach 中の人間にとってこれ以外の合理挙動が無い**
(= 子が止まったのに client が raw mode で画面を掴み続けるのは凍結と区別不能)。
client ローカルのハードコードが正しい配置であり、`attach --on-child-suspend` のような
client 側 flag は作らない。

### 3. auto-resume は daemon の責務として配線する — `run --on-child-suspend=notify|auto-resume`

[DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) 柱 2 が温存を認めた `OnChildSuspend::AutoResume` の **唯一実現可能な配置**
として、policy を daemon 側に置く:

- CLI: `run --on-child-suspend=notify|auto-resume` (default `notify`)。
  旧値 `follow` は `notify` に rename する (= daemon 視点では「leader に通知する」が
  正確な語。follow するかどうかは通知を受けた client の挙動 = §2 であり、daemon の
  policy 名に client の動詞を使うのは不正確)。
- 経路: `RunConfig` → `DaemonizeInit` (= `HYOUI_DAEMONIZE_INIT` JSON、既存の env 伝搬
  経路に field 1 個) → `DaemonConfig` → daemon の
  child stopped 処理。**新 protocol message / cap flag は不要**。
- daemon の child stopped 観測時:
  - `notify` (default): 現行通り leader (cap `child-state-v1`) に
    `SessionChildStoppedNotify` を送る。介入しない ([DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) 柱 2)。
  - `auto-resume`: `killpg(child_pgid, SIGCONT)` で即復帰させる。
    **その際 `SessionChildStoppedNotify` は送らない**。送ると leader client が follow で
    `raise(SIGSTOP)` した直後に子だけが復帰し、client が外側 shell に suspend された
    まま置き去りになる race が生じる (= 子は走っているのに観戦者が止まっている逆転状態)。
    notify 抑止により stopped → resumed が daemon 内で完結する。

決定根拠 (= kawaz 提示ユースケース、2026-06-11):

`hyoui run --detached -- claude` のような**無人 worker** では、child (= claude) 自身が
外向きに接続を張るリモート操作機能 (= Claude Code の /remote-control。claude プロセスが
NAT 越えで接続を維持し、スマホ / ブラウザの専用 UI からネイティブに操作できる) を
併用する運用が現実にある。child が self-suspend すると **claude プロセスそのものが
停止し、この接続維持・応答が全て死ぬ**ため、リモート側からは完全に手出し不能になる
(= hyoui を経由する以前に、子プロセス自身が提供していた接続性が失われる)。
「外側 API (`hyoui kill --signal=CONT`) で起こせるから『誰も起こせない』状況は無い」
([DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) 柱 2 の論拠) は構造的には正しいが、**大半のユーザにはその API が発見不能**
で、現実には混乱して Ctrl-C 連打で終了するのがオチである。子を走らせ続けること自体が
唯一の解であり、attach client が存在しない場面でそれができるのは daemon だけ — これが
auto-resume = daemon 責務 (client 側 policy 不採用、§Rejected) の決定根拠である。
default は引き続き `notify` (= 勝手に起こさない、[DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) 不変)。

> **📌 注記 ([DR-0030](./DR-0030-rw-attach-keeps-child-running.md)、2026-07-29)**: 本節の「勝手に起こさない」および下記
> Rejected alternatives の client 側配置却下は、**誰も rw attach していない時の規定**
> として維持される。rw attach client が居る間は DR-0030 の client 側 resume が発動し、
> 子は停止したまま留まらない。却下理由「client 側では無人時に発動できない」は、
> 発動条件が「client が居ること」そのものである経路には当たらないため、2 経路は
> 競合ではなく補完関係にある。

なお [DR-0015](./DR-0015-run-as-fork-plus-attach.md) §2.2 の「`on-child-suspend` policy は client の cap negotiate payload に
含め、daemon は leader の policy を覚える」という配置は、実装されないまま本 DR で
**daemon 常駐 policy (run 時固定) に置き換える** (= 部分 supersede)。leader の入れ替わり
ごとに policy が揺れない・leader 不在時も発動できる、の 2 点で daemon 配置が上位。

### 4. `run --timeout` / `--idle-timeout` を `--until` と同経路で daemon に配線する

削除ではなく配線を採用する。`--until` の DaemonizeInit → DaemonConfig → watcher 経路に
相乗りし、**終了条件の発動者を daemon に統一**する (= detach 後・client 全滅後も効く
semantics。client 側に置くと「attach している間しか効かない timeout」という直感に反する
代物になる):

- `--idle-timeout`: **master 出力の最終時刻基準** (= 子からの新 bytes が DUR 途絶)。
- `--timeout`: **daemon 起動時刻基準**の overall 上限。
- 発火時の終了手順は `--until` match と同じ finalize escalation
  (= killpg(SIGTERM) → CONT+TERM → grace → KILL、`session.rs` 実装済経路) を共用する。

### 5. pipe-through: 非 tty stdin の EOF で default `SendEof` + `--stdin-eof` で override

> **📌 本節は [DR-0042](./DR-0042-non-tty-stdin-is-the-childs-fd.md) が置き換える (2026-10-06)**: 非 tty の stdin は子の fd 0 にそのまま渡し、EOT は送らない。`--stdin-eof` は無い。以下は判断記録として残す。

`stdin が tty でない場合`、attach client は stdin EOF 観測時に default で EOT (0x04) を
子 PTY へ送出する (= 実装済 dead code `StdinEofAction::SendEof` の production 配線)。
override flag を attach / run 共通で用意する (run は exec attach に伝搬):

```
--stdin-eof=send-eof   # 非 tty stdin の default。EOF 時に EOT 送出
--stdin-eof=detach     # 現行挙動。EOF 時にそのまま切断 (子は daemon 配下に残る)
```

justify: 直接実行 (`echo "1+2" | bc`) なら pipe EOF は子に伝わって bc が終了する。
hyoui を挟むとそれが起きない現行挙動の方が**透過性の喪失**であり、default `SendEof` は
[DR-0005](./DR-0005-design-philosophy-external-automation.md) の透明性最優先と整合する透過性の**回復**である。

opt-out (`detach`) を必須で残す理由: EOT が EOF と解釈されるのは PTY が canonical mode
の時だけで、**raw mode の TUI には 0x04 がただの入力 byte として刺さる**
(= claude TUI 等では別意味の操作になり得る)。「pipe で流し込んで起動し、以降は
attach で対話する」用途では `detach` が正しい。

なお stdin が tty の場合は EOF が通常発生せず本 flag は無関係 (= 従来挙動)。

> **📌 注記 (2026-06-12、push 前レビューにより)**: 「非 tty stdin × raw TUI 子」のセルでは
> 本節の「透過性の回復」justify は成立しない。直接実行なら子は pipe EOF を観測できるが、
> hyoui 経由では子の stdin は PTY であり EOF が存在せず、EOT は入力 byte として刺さる。
> この構造的乖離は PTY ラップの本質で解消不能のため、pipe 入力で TUI を駆動する用途は
> `--stdin-eof=detach` を明示するのが正 (= usage にも明記)。default `send-eof` のまま
> raw TUI に pipe を繋ぐと、子が exit しないため client は子の終了まで残り続ける。
> なお「EOT 送出後に grace timeout で自動 detach」する緩和案も検討の上**不採用**
> (= 「子は正常だが時間がかかっているだけ」を false-positive で切り捨てる partial state
> 介入であり、[DR-0014](./DR-0014-transparency-and-empirical-verification.md) の規律に反する。子が exit しない限り client が残るのは意図)。

> **📌 注記 (2026-10-05、改行で終わらない入力の EOF)**: canonical mode の line discipline で 0x04 (VEOF) が EOF になるのは、未読の行が空 (= 行頭) の時だけである。それ以外の 0x04 は途中の行を区切りなしで読み手に渡すだけなので、`printf 'hoge' | hyoui run -- cat` のように入力の最後が改行で終わらないと、0x04 1 個では子が EOF を観測せず永久に read で止まっていた。**入力の最後の byte が改行 (LF / CR) でない時は 0x04 を 2 個送る** (1 個目で途中の行を確定、2 個目が行頭の EOF)。最後が改行、または何も送っていない時は 1 個のまま。CR を改行に数えるのは既定の ICRNL で LF に変換されて行を閉じるため。判定は `hyoui::stdin_eof::EofTracker` に置き、stdin を子へ送る経路はすべてこれを使う。
>
> 実測 (macOS、PTY に直接書いた場合): `cat` / `head -1` / `wc -c` / `sh` の `read` / python の `sys.stdin.readline()` / `sys.stdin.read()` は 2 個で EOF を観測して終わる。python の `input()` は tty では独自の読み方をするため 2 個では終わらず、3 個で終わるが末尾 1 文字を落とす (CPython の挙動。直接実行の pipe では起きない)。hyoui 経由で `input()` が 2 個で終わることもあるが、0x04 と前の bytes が別の read に分かれるかどうかの時機に依存する。raw mode の子には 2 個とも入力 byte として刺さる点は上の注記のとおり。

#### Update (2026-10-05): `--detached` でも非 tty stdin を子に届ける

本節は attach client が stdin を読む経路だけを決めていたため、`hyoui run --detached` は呼び出し元の stdin に触れず (daemon の stdin は `/dev/null`)、`printf ... | hyoui run --detached -- cmd` や `claude <<<prompt` の子は何も受け取らなかった。**`--detached` の有無で子が受け取る入力と EOF が変わる** のは、本節が回復した透過性 ([DR-0005](./DR-0005-design-philosophy-external-automation.md)) の取りこぼしなので、detached に広げる。

決定:

- 呼び出し元の stdin が tty でない (pipe / file / socket / `/dev/null` 等) 時、`run --detached` は **その fd を daemon に引き継ぎ、daemon が読んで子 PTY の master に書く**。子の stdin は PTY のまま (= 子の isatty も、外からの `hyoui input` / attach も保つ。子に fd を直接渡すとどちらも崩れる)
- `run --detached` は今どおり daemon の ready 通知を待ってすぐ戻る。転送は daemon 側で続く (= `tail -f |` のような終わらない入力でも run は止まらない)
- EOF は `--stdin-eof` (`send-eof` 既定 / `detach`) を attach と同じ意味で効かせる。EOT の個数も attach と同じ判定 (上の注記)
- stdin が tty の時は今どおり触らない (= detached は端末を読まない)
- **`/dev/null` も他の非 tty と同じく扱う** (kawaz 裁定 2026-10-05)。attach も detached も 0 byte を流して EOF で EOT を送る。子が EOT をどう解釈するか (raw mode の TUI に 0x04 が刺さる等) は hyoui の責務外で、attach と detached で同じ結果になることだけを保証する。`/dev/null` を「入力なし」として特別扱いする案は、attach と detached のどちらかを直接実行や他方とずらすことになるので採らない
- 判定は `hyoui::stdin_eof` の pure 関数 (`attach_eof_action` / `detached_forward`、入力は stdin が tty かどうかと `--stdin-eof` の明示値だけ) に置き、CLI はそれを呼ぶだけ

方式 (daemon 側、`daemon::stdin_forward`):

- **fd の受け渡し**: daemon child は fd 0 として受け取り、`Session::start` の fork より前に `F_DUPFD_CLOEXEC` で別番号に移して fd 0 は `/dev/null` に戻す。fd 0 で持ち続けないのは、(1) upgrade の self-exec ([DR-0028](./DR-0028-daemon-graceful-upgrade-self-exec.md)) は fd 0 を引き継ぐので、転送しない新プロセスが pipe を持ち続ける (子 PTY は fd 0 を slave で上書きするので漏れないが、upgrade には効かない)、(2) daemon が pipe を持ち続けると転送をやめた後も書き手に EPIPE が届かない、ため。CLOEXEC は複製した fd が子 PTY と upgrade の exec に漏れないためのもの。daemon に fd 0 を `/dev/null` 前提で読むコードは無い (grep で確認)。別の fd 番号で渡す案は `Command` の fd 指定に `unsafe` (pre_exec) が要り、`hyoui-cli` の `forbid(unsafe_code)` と相容れないので採らない
- **読み**: 引き継いだ fd は専用の reader thread が blocking のまま読み、CLOEXEC 付きの内部 pipe に書く。serve loop は内部 pipe の読み側を nonblocking で poll する。引き継いだ fd 自体を nonblocking にして poll に入れる形は採らない。O_NONBLOCK は open file description 単位なので、同じ pipe を共有する呼び出し元側の読み手 (例: shell の `while read` ループ) にまで EAGAIN を見せる ([DR-0037](./DR-0037-daemon-nonblocking-event-loop.md) E-1 が継承 fd に O_NONBLOCK を付けない理由と同じ)。また通常ファイルは poll が常に ready を返すので、nonblocking にしても遅い fs で read が止まる ([DR-0037](./DR-0037-daemon-nonblocking-event-loop.md) I-2 の「blocking が本質の IO は loop の外」)
- **書き**: serve loop は内部 pipe から 1 chunk (8 KiB) 読み、master に nonblocking で書く。書き切れない間は内部 pipe を poll から外して master の `POLLOUT` を待つ (= 読み続けて溜め込まない。滞留は chunk 1 個 + 内部 pipe の容量で頭打ち)。master への書き込みで serve loop が待つことは無い ([DR-0037](./DR-0037-daemon-nonblocking-event-loop.md) I-1)。子が読まない時は書き手側の pipe が詰まり、書き手が待つ (= 直接実行と同じ backpressure)
- **lock**: lock を誰かが握っている間 ([DR-0022](./DR-0022-input-invocation-auto-lock.md)) は書かずに止まり、解けたら再開する。attach の stdin は lock 中に `client.lock-not-held` で捨てられるが、daemon の転送は止まって待つ方を選ぶ (= 入力を捨てない。holder の入力列に割り込まない、の両方を満たすため)
- **子 exit 後**: 転送をやめる (= 書く相手が居ない)。reader thread は daemon の終了で消える

[DR-0014](./DR-0014-transparency-and-empirical-verification.md) の介入判断 self-check への答え:

- **既存 DR で justify されているか**: 本節の pipe-through (透過性の回復、[DR-0005](./DR-0005-design-philosophy-external-automation.md)) の適用範囲を detached に広げるもの。新しい介入の種類は足していない (EOF の EOT は本節の既決)
- **必然か**: detached の有無で子の挙動が変わるのは透過性の欠落で、`claude <<<prompt` を detached で起動すると prompt が届かない。回避策 (`hyoui input "$S" file:- key:C-d`) は存在するが、呼び出し方で子の入力が変わること自体を直す必然がある
- **最小介入か**: 子の stdin・PTY・env は変えず、daemon が master に書くだけ。転送は stdin が非 tty の時だけ起き、tty は従来どおり何もしない
- **kernel / PTY / shell の再発明でないか**: 入力は PTY master への write で、EOF は line discipline の VEOF に任せる。子に pipe を直接渡すのが kernel の素の形だが、PTY を通さないと isatty と外からの操作が崩れるので PTY を通す
- **新 protocol message / cap flag**: 無し。daemon への受け渡しは既存の `HYOUI_DAEMONIZE_INIT` JSON に field 1 個 (`stdin_forward`) と fd 0 の継承のみ

残る差・制約:

- **`/dev/null` から起動する対話の子**: stdin を `/dev/null` にして `--detached` で `bash -i` / `zsh -i` / `--login` の shell を起動すると、EOF の EOT で shell は 2 秒以内に終わる (実測。stdin を開いたままの FIFO にすると残る)。attach でも同じ結果で、上の裁定どおり hyoui は子の解釈に関与しない。子を残したい起動元 (agent の Bash ツール、web gateway の `--login --detached` など stdin が `/dev/null` になる経路) は `--stdin-eof=detach` を付ける。既存の e2e で detached session を `/dev/null` から作るもの (`web_e2e_api` / `ctrlz_suspend_client`) もそうしている
- **stdin を共有するループ**: `while read l; do hyoui run --detached -- x; done < list` は daemon が stdin の残りを読み切る (attach と `ssh` で既にある罠と同じ)。`</dev/null` を付ければ残りを読まれない (その場合も子には EOF の EOT が届く)
- **record**: daemon が転送した bytes は record ([DR-0016](./DR-0016-tty-io-record.md)) の `in` event に載らない。`in` event は送信元 `client_id` を必須とし、daemon 自身の入力を表す送信元が record format に無いため。必要になったら record format 側で送信元の種類を足す
- **upgrade**: 転送中に self-exec upgrade ([DR-0028](./DR-0028-daemon-graceful-upgrade-self-exec.md)) すると、内部 pipe と reader thread は exec で消え、引き継いだ fd も CLOEXEC で閉じる (= 書き手は EPIPE を受ける)。upgrade 後の daemon は転送しない
- **継承した無関係の fd**: daemon は呼び出し元から継承した fd 3 以降を閉じない。呼び出し元が stdin と同じ pipe の書き側を CLOEXEC 無しで持ったまま `hyoui run --detached` を起動すると、daemon 自身が書き側を持つことになり EOF が来ない (shell の `exec 3<>fifo` 等。転送が無かった時は stdin を読まないので表に出なかった)

### 6. `attach --exclusive` / `--detach-others` は parse 段で「未実装」エラー化

silent no-op (= 指定が黙って無視される) の放置は [DR-0014](./DR-0014-transparency-and-empirical-verification.md) 検証主義違反のため、
実装が入るまで parse 段で「未実装」を明示するエラーを返す (= `hyoui detach` 等の
予約エラーと同じ流儀、[DR-0004](./DR-0004-cli-subcommand-design.md))。実装自体は本 DR の射程外として別 issue に切り出す。

> **Update (kawaz 裁定 2026-07-29)**: 本節の決定は長らく未実装で、parse を通過して
> daemon まで到達していた。裁定により parse 段封鎖を実施し、help / completion からも
> 除去した (= 決定と実態の乖離を解消)。daemon 側の判定は `kill` 経路が使うため残す。

### 7. help 残骸の除去

`usage_run()` に残る `--on-parent-suspend` の記載 (= parser からは [DR-0015](./DR-0015-run-as-fork-plus-attach.md) で削除済)
を除去する。「指定するとエラーになるオプションが help に載っている」状態の解消。

## Update (2026-06-12): policy の runtime 変更 + 可視化 (`hyoui set` / status / list)

§3 の「daemon 常駐 policy (run 時固定)」を「**run 時初期値 + 実行時変更可**」に拡張する
(kawaz 指示、2026-06-12):

- **CLI**: `hyoui set <session> on-child-suspend=notify|auto-resume` (汎用 key=value 動詞。
  将来の runtime 設定変更も同じ動詞に載せる)。`hyoui status` に現在値を表示、
  `hyoui list` に policy 列を追加。
- **protocol**: 設定変更の request/ack message (`set.request` / `set.ack`、cap `set-v1`)
  を追加する。本 DR 初版の「新 protocol message / cap flag は不要」はこの拡張で
  **部分的に失効** (= 必然性が生じたため追加する。DR-0008 の cap negotiate 流儀に従う)。
  新 client → 旧 daemon は handshake の cap intersect で `set-v1` が落ちるため、CLI は
  接続段階で「daemon 未対応」を判定して**専用 exit code (4) の明示エラー**にする
  (= silent no-op 禁止 [DR-0014](./DR-0014-transparency-and-empirical-verification.md)。既存コマンドの cap 未対応は daemon 側 `error` 経由
  exit 1 だが、set は送信前に client 側で判定できるため早期に弾く)。
- **可視化 field**: `StatusResponse` に現在 policy (`on-child-suspend`) と **daemon
  バイナリ version** (`daemon-version`) を後方互換 (serde default) で追加する。version
  は下記決定根拠の「旧バイナリで起動した worker」事故を外から検出する診断 field。
  policy は `Option` で運び、**field を送らない旧 daemon は CLI が `-` / null (unknown)
  と表示する** (= 既定値 `notify` に倒して断定表示すると、policy 対応済・報告未対応の
  daemon に対して実際と逆の値を出しうるため)。
- **記録**: policy 変更は record の lifecycle event (`policy-changed`、変更者 client id +
  時刻) に残す (= 誰がいつ変えたか追える、[DR-0016](./DR-0016-tty-io-record.md) の lifecycle 流儀)。

決定根拠 (= 実証事例): v0.6.3 リリース直後の実機検証で、PATH に残った旧バイナリ
(0.6.1 = flag が parse-only no-op) で worker を起動してしまい、**policy が外から確認
できないため「auto-resume が効いていない実験」に誰も気づけなかった**。可視化 (status/list)
は誤運用の検出に、runtime 変更は「立てっぱなしの worker を作り直さずに policy を直す」
(detached worker の長期運用) に、それぞれ必然がある。

## Rejected alternatives

### auto-resume を client ローカルに縮退 (= 監査の片方の系統の案)

監査 2 系統の唯一の意見相違点。「daemon が policy を覚える必然性は薄く、attach client の
ローカル設定 (= notify 受信時に resume request を返す) に縮退すれば protocol / config の
追加が不要」という案。

却下理由: **auto-resume が本当に必要なのは誰も attach していない時**であり、client 側
policy では発動者が不在 (= detached worker の self-suspend で誰も resume request を
送れない)。「attach 中なら人間が居る = follow が正解 (§2)、無人なら client が居ない」
ため、client 配置の auto-resume には**有効な発動場面が存在しない**。

### auto-resume を削除して待つ (= 透過原則的な最有力案)

「ユースケースが出るまで削除し、外側 API (`hyoui kill --signal=CONT`) で代替」する案。
監査 findings の時点では透過原則 ([DR-0005](./DR-0005-design-philosophy-external-automation.md)) 整合の第一候補だった。

却下理由: kawaz 提示の無人 worker ユースケース (§3 決定根拠) が既に実在する
(= 「ユースケースが出るまで」の条件が満たされた)。外側 API は「知っている人には
ある」だけで一般ユーザには発見不能であり、child 自身が提供するリモート接続性が
死んだ後では実質復帰手段が無い。
また [DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) が AutoResume の opt-in 温存を明文化しており、削除はその覆しに当たる
(= 覆すだけの新根拠が無い)。default は `notify` のままなので透過原則の侵食も無い
(= opt-in した者だけが介入を受け取る)。

### `--timeout` / `--idle-timeout` を削除する

「no-op を消すだけなら削除が最小」という案。

却下理由: 無人 worker 運用 (= 本 DR の auto-resume と同じユースケース系) では
「放置された worker の暴走・hang を時限で刈る」需要が現実的で、`--until` という
完成済の daemon 側終了条件経路が既にあるため**配線コストが小さい**。終了条件
(until / timeout / idle) は同族であり、発動者を daemon に統一して揃える方が
一貫する。削除して後から再追加すると flag 名・semantics の再設計を二度払う。

### `--mode` を温存して再定義する

`headless` に「attach しない + 仮想サイズ + policy preset」の新しい意味を与えて
配線する案。

却下理由: §1 の通り、構成要素が全て既存 / 本 DR の直交フラグで表現可能。
preset は「フラグの組合せに名前を付ける」糖衣でしかなく、現時点で糖衣を要するほど
組合せが煩雑でもない (= `--detached --size=200x50 --on-child-suspend=auto-resume` で
worker 起動は 1 行)。多重定義 (`attach --mode` / `LockMode`) の解消益が上回る。

## Consequences

- **breaking change**: `run --mode=...` を指定している script はエラーになる。
  `--on-child-suspend=follow` も値 rename (`notify`) によりエラーになる。
  v1.0 未満のため許容 (= v1.0 未満は breaking change を許容する方針)。エラーメッセージには移行先
  (= `--mode` → 直交フラグ、`follow` → `notify`) を明記する (= migration hint、
  help / error message に限る)。
- **[DR-0001](./DR-0001-bgfg-jobcontrol-two-axis.md) の partial supersede**: §デフォルト (モード別 preset) を本 DR で廃止。
  DR-0001 冒頭に注記を追加する (= 軸 2 は DR-0015、軸 1 default は DR-0017、preset は
  本 DR、で旧 2 軸設計の supersede が完結)。
- **[DR-0015](./DR-0015-run-as-fork-plus-attach.md) §2.2 の部分置き換え**: 「policy は cap negotiate payload」の配置を
  「daemon 常駐 policy (run 時固定)」に変更 (§3)。`SessionChildStoppedNotify` /
  `SessionChildResumeRequest` message 自体は不変。
- **auto-resume 時の可観測性**: notify 抑止 (§3) により leader は stop/resume を
  message では知れないが、stopped → resumed は record の lifecycle event と
  `list` / `status` で観測可能 ([DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) 柱 2 の可観測性要件で担保)。
- **新 protocol message / cap flag は不要**: DaemonizeInit JSON への field 追加
  (= `on_child_suspend` / `timeout` / `idle_timeout`) と attach への flag 伝搬のみ。
- **射程外 (= 別途対応、findings 参照)**: SIGWINCH 未配線 (= DR-0006 §6 の実装漏れ修復、
  最優先級だが本 DR の決定対象ではない)、`screen dump/snapshot --timeout` no-op、
  daemon のシグナル堅牢化。
- **実装後の検証要件 (= [DR-0014](./DR-0014-transparency-and-empirical-verification.md) 流マトリクス)**:
  - auto-resume: detached (leader 不在) / attached (leader 有) × self-suspend (^Z 由来
    SIGTSTP / kill -STOP) で「子が復帰する・client が置き去りにならない」を実機確認
  - `--stdin-eof`: canonical 系 (bc / cat) × raw TUI 系 (vim / claude) × `send-eof` /
    `detach` で「EOF が伝わる / 0x04 が刺さらない」を確認
  - timeout 系: attach 有無 × idle / overall × `--until` 併用で発火と escalation を確認

## Implementation

- `hyoui::cli`: `Mode` enum / `run --mode` 削除、`OnChildSuspend` の値 rename
  (`Follow` → `Notify`)、`--stdin-eof` 追加 (run / attach)、`--exclusive` /
  `--detach-others` の未実装エラー、`usage_run()` の `--on-parent-suspend` 残骸除去、
  completion 追従
- `hyoui-cli::daemonize`: `DaemonizeInit` に `on_child_suspend` / `timeout_ms` /
  `idle_timeout_ms` (serde default で旧 JSON 互換)
- `hyoui::daemon`: `DaemonConfig` に同 field、child stopped 処理に AutoResume 分岐
  (= killpg(SIGCONT) + notify 抑止)、timeout / idle watcher (= UntilWatcher と
  finalize escalation を共用)
- `hyoui-cli::main` / attach: run → exec attach への `--stdin-eof` 伝搬、
  非 tty stdin の default `SendEof` 配線 (= `with_stdin_eof_action`)
- §5 Update (2026-10-05): `hyoui::stdin_eof` (EOF 判定・EOT の個数・attach / detached の
  方針)、`hyoui::daemon::stdin_forward` (reader thread + 内部 pipe + serve loop の
  nonblocking 書き込み)、`hyoui-cli::daemonize` (`DaemonizeInit.stdin_forward`、fd 0 の
  CLOEXEC 付け替え)

## 関連

- [DR-0001](./DR-0001-bgfg-jobcontrol-two-axis.md) — jobcontrol 2 軸 (= preset 表を本 DR で廃止、partial supersede)
- [DR-0005](./DR-0005-design-philosophy-external-automation.md) — 思想 (= pipe-through default SendEof の透過性回復を justify)
- [DR-0006](./DR-0006-cli-ground-rules.md) — CLI ground rules (= `--exclusive` / `--detach-others` の原典)
- [DR-0014](./DR-0014-transparency-and-empirical-verification.md) — 検証主義 (= silent no-op 禁止、実装後マトリクス要件)
- [DR-0015](./DR-0015-run-as-fork-plus-attach.md) — run = fork + exec attach (= 軸 2 廃止の正本、§2.2 policy 配置を本 DR で変更)
- [DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) — notify-only default + AutoResume opt-in 温存 (= 本 DR §3 がその配置を確定)
- [docs/findings/2026-06-11-signal-suspend-interaction-audit.md](../findings/2026-06-11-signal-suspend-interaction-audit.md) — 2 系統監査の正本 (= no-op 棚卸し + 相互作用マトリクス)

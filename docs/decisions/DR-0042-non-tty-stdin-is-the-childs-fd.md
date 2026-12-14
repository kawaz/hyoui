# DR-0042: 非 tty の stdin は子の fd 0 にそのまま渡し、PTY は制御端末と出力にだけ使う

- Status: ✅ 実装済 (2026-10-06)。決定 1〜5 は kawaz 裁定 (2026-10-06)。決定 6 (失敗時は起動・接続を拒否する) はレビューの指摘を受けて足した方針 (2026-10-06)。e2e は `crates/hyoui-cli/tests/stdin_pipe_through.rs`。daemon の stdout / stderr の扱い (ready 前に fd 2 を session log へ付け替える) は DR-0037 Q3 が正本
- Date: 2026-10-06
- Supersedes (部分): DR-0019 §5 (pipe-through: 非 tty stdin の EOF で EOT を送る、`--stdin-eof`、2026-10-05 の注記と「Update: `--detached` でも非 tty stdin を子に届ける」)
- Related: DR-0005 (透過原則), DR-0014 (介入 self-check と検証主義), DR-0015 (run = fork daemon + exec attach), DR-0017 (session anchor: daemon が制御端末を持ち、子を同 session の foreground にする), DR-0028 (upgrade の self-exec と継承 fd), DR-0029 (attach は覗き窓、Ctrl+Z ガード), DR-0016 (record の `in` event), DR-0039 決定 1 (gateway からログイン shell を作る)
- Origin: `claude <<<'プロンプト'` が `hyoui run` 経由で送信されない報告 (2026-10-05) からの調査と PoC (2026-10-06)。PoC とシェルとの対応は Context

## Context

`claude <<<'プロンプト'` は直接実行だとプロンプトが送信されるが、`hyoui run` を通すと入力欄に残って送信されない。DR-0019 §5 は呼び出し元の非 tty stdin の bytes を子の PTY master に書き、終わりに EOT (0x04) を送っていた。子の stdin は PTY のままなので、同じ bytes が子からはキー入力に見える。

直接実行の claude は非 tty の stdin を最初のプロンプトとして読み、その後のキーは `/dev/tty` から読む。hyoui を通すと bytes が claude の raw 化より前にキーとして届き、末尾の CR は ICRNL で LF になって送信にならない。LF を CR に変えて送る、子が raw になるまで待ってから送る、のどちらも claude では直らない (実測。raw 化の直後に CR を届けても、claude が入力を受け付ける準備は raw 化より遅れるので送信にならない)。

同じ構造から次のずれも出ていた。

- `printf 'a\003b\000c\n' | hyoui run -- od -c` は 0x03 が ISIG で SIGINT になり rc=130 (直接実行は `a 003 b \0 c \n`)。バイナリが運べない
- `printf 'hi\nthere' | hyoui run -- cat` の出力に PTY の echo と EOT の痕跡 (`^D\b\b`) が混ざる
- 改行で終わらない入力は EOT を 2 個、python の `input()` は 3 個要るなど、EOF を line discipline の VEOF で模す限り子ごとの差が残る
- raw mode の TUI には EOT がただの入力として刺さるので `--stdin-eof=detach` を併用させていた

対話の bash が `cmd | tui` を起動する時、bash は pipe を `tui` の fd 0 に dup2 し、fd 1 / 2 と制御端末は自分の tty のまま渡す。stdin の bytes を端末に流し込むことはない。`tui` は stdin が tty でないので `/dev/tty` を開いてキーを読む。hyoui の子に対して hyoui は bash の位置に立ち、hyoui の PTY が bash の tty に当たる。hyoui の spawn 構造 (DR-0017) で fd 0 だけを pipe にした PoC では、claude / fzf / less / cat / python3 -I / bash の全部が直接実行と同じに動いた (下の表)。

PoC は hyoui の spawn 構造 (`crates/hyoui/src/sys/raw.rs` の `openpty_fork_anchor_exec`: anchor が setsid + TIOCSCTTY、子が setpgid + tcsetpgrp) を python で再現し、子の fd 0 だけを pipe に、fd 1 / 2 と制御端末を PTY にしたもの。キーは PTY master に直接書いた (attach / `hyoui input` が daemon 経由で master に書くのと同じ経路)。

| 対象 | 直接実行 (stdin = pipe、tty あり) | PoC (fd 0 = pipe、制御端末 = PTY) |
|---|---|---|
| claude 2.1.290 | pipe の内容が最初のプロンプトとして送信され、その後の打鍵 + CR も送信される | 同じ (env の `CLAUDECODE` 等を外した版・外さない版とも) |
| claude、DR-0019 §5 の方式 (bytes を master に流し EOT) | — | 最初のプロンプトが送信されない。後の打鍵は送信される |
| fzf 0.74.1 | pipe を一覧に読み、キーで選べる | 同じ |
| less 668 | pipe を表示し、`G` / `q` が効く | 同じ |
| cat | 改行で終わらない末尾も出して EOF で終わる | 同じ (EOT 不要) |
| python3 -I / bash | stdin が pipe なので非対話 (`isatty(0)` が偽) | 同じ |

bash との違いは 2 つある。

- **端末が 2 段になる。** 利用者の端末と hyoui の PTY の間を attach client が中継するので、bash で「キーが端末から子へ直接届く」部分を attach client が担う
- **呼び出し元に端末が無くても PTY を作れる。** bash には無い、`tmux new-session -d` の振る舞いである。tmux の detached session の子の stdin は呼び出し元の stdin ではなく pty である

## 介入判断 self-check (DR-0014)

- **既存 DR で justify されているか**: 本 DR は介入を減らす。DR-0019 §5 が持っていた介入 (stdin の bytes を PTY master に書く、EOT を合成して送る、daemon の reader thread と内部 pipe、lock 中の停止) を全部取り除き、kernel の fd 継承に置き換える。fd の配線は DR-0015 の fork daemon と DR-0017 の spawn 構造の中で行い、新しい種類の介入は足さない
- **必然か**: 子から見た stdin を直接実行と揃えるのが目的で、直接実行で `echo x | prog` とした時 prog の stdin は pipe である。PTY に変えて流し込む方が非透過で、`claude <<<prompt` が送信されない、バイナリが運べない、の実害が出ている
- **最小介入か**: hyoui がするのは「子の fd 0 に何を dup2 するか」を選ぶことだけで、bytes に触れない。stdin が tty の時と `--pty-stdin` の時は今どおり PTY slave を dup2 する
- **kernel / PTY / shell の再発明でないか**: EOF は pipe / file の EOF そのもの、書き手への EPIPE は kernel が返す。bash の pipeline と同じ配線で、EOT による EOF の模倣をやめる
- **partial state を hyoui の裁量で破棄する介入か**: 該当しない。hyoui は子の bytes / signal / process state を読まず、「壊れている」と判定して捨てるものが無い (DR-0019 §5 の EOT の合成と転送の停止が無くなる)。配線に失敗した時も、別の配線に倒して状態を作り替えず、起動か接続を止めて利用者に返す (決定 6)
- **新 protocol message / cap flag**: 無し。daemon への受け渡しは既存の `HYOUI_DAEMONIZE_INIT` JSON の field と fd 0 の継承で、`--stdin-eof` を attach に伝える経路は消える
- **既存 DR の未実装**: 本 DR の対象範囲で DR が約束して未実装のものは無い。DR-0019 §5 は実装済みで、それを置き換える

## Decision

### 1. 呼び出し元の stdin が tty でない時、その fd を子の fd 0 にする

- `hyoui run` は呼び出し元の stdin が tty でない (pipe / file / socket / `/dev/null` 等) 時、その fd を子の fd 0 にそのまま渡す。子の fd 1 / 2 と制御端末は今どおり PTY slave である
- `--detached` の有無で同じ。どちらも daemon が fd を受け取って子に渡す (決定 2)
- stdin が tty の時は今どおり子の stdin も PTY slave にする
- `/dev/null` も他の非 tty と同じく子に渡す。子はすぐ EOF を読む (直接実行で `prog </dev/null` とした時と同じ)。`bash -i` などの対話 shell は EOF で終わる。端末から切り離した起動元 (agent の Bash ツール、web gateway など) で対話の子を残したい時は決定 3 の指定を使う
- `hyoui input` は PTY master に書くので、stdin を読む子 (`cat` 等) に pipe を渡した後は、その子の stdin には届かない (直接実行で pipe を渡した時と同じ)。`/dev/tty` からキーを読む子 (claude / fzf / less 等) には届く

理由: 子から見た stdin を直接実行と同じにする (DR-0005)。EOF・バイナリ・EPIPE の扱いが kernel のものになり、子ごとの差が消える。

### 2. fd は spawn の前に渡し、hyoui はどのプロセスも fd を持ち続けない

- daemon は受け取った fd を子の spawn の時に fd 0 へ dup2 し、spawn が返った直後に自分の分を閉じる。daemon 自身の fd 0 は spawn の前に `/dev/null` にする (upgrade の self-exec (DR-0028) は fd 0 を引き継ぐので、そこに pipe を残さない)
- daemon が持つ複製は CLOEXEC 付きで、子の exec と upgrade の exec のどちらにも漏れない (子には dup2 で作った fd 0 だけが渡る)
- 非 detached の `run` も daemon に stdin を継承させる (DR-0015 の fork daemon は `run --detached` と同じ経路なので、渡し方は 1 つ)。exec する attach client は stdin を読まない (決定 4)
- 結果として pipe の読み手は子だけになる。子が先に終われば書き手は EPIPE を受け、書き手が閉じれば子は EOF を読む (直接実行と同じ)

理由: hyoui のプロセスが fd を持ち続けると、子が stdin を閉じたり終わったりしても書き手に EPIPE が届かない。daemon が spawn の時点で手放せば、hyoui は配線するだけで pipe の寿命に関与しない。

### 3. 子の stdin を PTY にする指定: `run --pty-stdin`

- `hyoui run --pty-stdin` は呼び出し元の stdin を子に渡さず、子の stdin も PTY slave にする。呼び出し元の stdin が tty の時は指定しなくても同じ結果になる (指定は無害)
- 用途は、端末から切り離した起動元から外から `hyoui input` / attach で操作し続ける shell / REPL を起動すること (`hyoui run --detached --pty-stdin -- bash -i`、`tmux new-session -d` に当たる)。操作し続ける使い方は起動側が明示する (`bash` を継続操作で使うなら `-i` を付けるのと同じ考え方)
- `--detached` と組み合わせても、非 detached でも同じ意味である。非 detached では attach client のキーが子の stdin に届く
- 指定した時、呼び出し元の stdin は daemon にも渡さない (daemon の stdin は `/dev/null`)

名前の理由: 子の stdin が何になるかをそのまま言う。hyoui の利用者は子が PTY の中で動くことを知っており (`hyoui run — run a command inside a PTY`)、「stdin も PTY」で意味が閉じる。`--no-stdin` は「子に stdin が無い」と読めて逆の誤解を招き、`--interactive` は DR-0019 で消した `--mode=interactive` と、docker の `-i` (= stdin を渡す、本指定と逆) の両方とぶつかる。`--stdin=pty|inherit` の値付きは選べる値が実質 1 つで、`--stdin-eof` の 2 値と同じく値の組み合わせを背負うだけになる。

### 4. attach client は呼び出し元の stdin を子に流さない。キーは入力端末から読む

- attach client (単独の `hyoui attach` と、`hyoui run` が exec する attach) は stdin を子に流さない。単独の `hyoui attach S < file` は bash の `fg` と同じく子の fd を差し替えない。稼働中の子へ流し込む時は `hyoui input` を使う
- attach client の入力端末は「stdin が tty なら stdin、そうでなければ `/dev/tty`」とする。raw 化、SIGWINCH、外側端末のサイズ、キーの読み取り、Ctrl+Z ガード (DR-0029) は全部この入力端末を対象にする
- 制御端末の有無は `/dev/tty` が開けるかで決める。開けない理由が「制御端末が無い」(ENXIO。Claude の Bash ツール等) の時だけ、キー入力なしで出力を中継する (エラーにしない)。終わり方は子の exit (exit code を伝える) か `hyoui detach` か接続の喪失
- 制御端末がある時は、その実体 (`/dev/ttys005` 等、kernel が持つ制御端末の device 番号から引く) を `O_NOCTTY` の読み専用で開いて入力端末にする (入力端末に対して行うのは read / poll と raw 化・サイズの取得だけで、どれも読み専用の fd で効く)。macOS の `/dev/tty` は `poll(2)` に `POLLNVAL` を返し、poll で入力を待つ attach client の入力端末にできない (実測 2026-10-06)。Linux の `/dev/tty` は poll できるのでそのまま開く。制御端末があるのに実体を引けない・開けない時は出力だけの中継に倒さず、決定 6 で attach を終える
- stdin が tty でない attach client は、自分の fd 0 を `/dev/null` に置き換えてから daemon に接続する (`hyoui run` が exec した attach が pipe の読み手として残ると、決定 2 の EPIPE が書き手に届かない)。置き換えられなければ決定 6 で attach を終える
- 入力の配線 (fd 0 の置き換えと入力端末) は daemon に接続する前に確定させる
- 入力端末の EOF / read error は今どおり自分から離脱する (detach)。子には何も送らない
- `hyoui run` が子の初期サイズを外側端末から取る時も同じ規則で入力端末を選ぶ (stdin が pipe でも、`/dev/tty` があればそのサイズで子を起動する)

理由: キーは端末から子へ届くもので、stdin のデータとは別物である (bash で pipe + キーボードのプログラムを使う時と同じ)。単独の attach が stdin を流すと、run と attach で非 tty stdin の意味が分かれる。

### 5. 消すもの

- `--stdin-eof` (run / attach)、EOF での EOT の送出 (改行で終わらない入力の 2 個を含む)、`hyoui::stdin_eof`、daemon の stdin 転送 (`daemon::stdin_forward`、reader thread と内部 pipe)、`DaemonizeInit.stdin_forward`、attach の `with_stdin_eof_action` / `send_stdin_eof`
- v1.0 前なので互換は持たない (`--stdin-eof` は未知の option としてエラーになる)

### 6. 失敗したら起動・接続を拒否する (fail closed)

本 DR の配線に失敗した時は、別の配線に倒して黙って続けず、原因と次の行動を stderr に書いて非 0 で終わる。

- daemon が呼び出し元の stdin を子に渡す準備 (CLOEXEC 付きの複製、自分の fd 0 の `/dev/null` 化) に失敗したら、子を spawn せず daemon の起動失敗にする。ready を通知しないので、`hyoui run` (`--detached` の有無とも) は起動失敗として非 0 で終わる。次の行動として、fd の上限と stdin を確かめるか、stdin を渡さないなら `--pty-stdin` で起動し直すことを書く
- attach client が自分の fd 0 を `/dev/null` に置き換えられなければ、daemon に接続せずに非 0 で終わる
- 制御端末があるのに入力端末を開けなければ (決定 4)、daemon に接続せずに非 0 で終わる。次の行動として、stdin を端末のまま実行し直すか、キー入力が要らないなら `hyoui tail` / `hyoui screen dump` で観測することを書く

理由: 失敗時に PTY や入力無しに倒すと、利用者が選んでいない配線で子や attach が動き、pipe の中身が届かない・キーが効かない・書き手に EPIPE が届かない、が黙って起きる。どの配線で動いているかが利用者から見えなくなるのは透過原則 (DR-0005) に反する。

## Rejected alternatives

| 案 | 理由 |
|---|---|
| bytes を PTY master に流し、EOF を EOT で送る (DR-0019 §5) | 子からはキー入力に見え、`claude <<<prompt` が送信されない。ISIG / ICRNL / echo がかかりバイナリが運べず、EOF の模倣は子ごとに個数が違う |
| 流し込み時に LF を CR に変える / 子が raw になるまで待ってから送る | claude では直らない (実測)。直ったとしても子の内部状態を推測する介入になる |
| `/dev/null` を「入力なし」として特別扱いし子の stdin を PTY にする | 直接実行の `prog </dev/null` とずれる。種類で分けず、PTY にしたい起動元は決定 3 で明示する |
| `--pty-stdin` を既定にし、渡す方を指定にする | 直接実行と揃えるのが本 DR の目的で、既定が非透過になる。`tmux new -d` 相当は呼び出し元に端末が無い時の特殊な使い方 |
| 単独の attach で非 tty stdin を子の PTY に流す | 稼働中の子の fd 0 は後から差し替えられず、PTY に流すのは本 DR が捨てる形そのもの。run と attach で意味が分かれる。流し込みは `hyoui input` が担う |
| `/dev/tty` が無い attach をエラーにする | Claude の Bash ツールや CI から `hyoui run` / `attach` を使えなくなる。出力の中継と exit code の伝搬は端末が無くても成り立つ |
| 配線に失敗したら PTY / 入力無しに倒して続ける (子の stdin を PTY にする、キー無しで中継する、pipe を持ったまま中継する) | 利用者が選んだ配線と違う形で黙って動く。pipe の中身が子に届かない、キーが効かない、書き手に EPIPE が届かない、が起きても利用者に見えない。違う配線で動かしたい時は利用者が `--pty-stdin` 等で明示する |
| fd を SCM_RIGHTS で daemon に送る | daemon は run が spawn する子プロセスなので継承で足りる。protocol と後始末が増える |
| daemon が fd を持ち続け、子の exec 後に閉じる | 子が先に stdin を閉じたり終わったりしても書き手に EPIPE が届かない。upgrade の self-exec にも漏れる |

## Consequences

- `printf 'a\003b\000c\n' | hyoui run -- od -c` が直接実行と同じ出力になり、`claude <<<prompt` が直接実行と同じく最初のプロンプトとして送信される
- 子の `isatty(0)` は stdin が非 tty の時に偽になる (直接実行と同じ)。python / bash は stdin が pipe なら非対話で動く
- 端末から切り離した起動元 (agent の Bash ツール、web gateway、`</dev/null` を付けた script) が `hyoui run --detached -- bash -i` のような対話の子を作ると、子は stdin の EOF で終わる。残したい時は `--pty-stdin` を付ける (DR-0039 決定 1 の gateway のログイン shell も同じ)
- `hyoui run -- cmd < file` を端末から実行すると、attach client のキーは `/dev/tty` から子の PTY に届く。`cmd` が stdin を読むプログラムならキーは `cmd` の stdin には届かない (直接実行と同じ)
- record (DR-0016): 非 tty stdin の bytes は hyoui を通らないので `in` event に載らない。attach client のキーは今どおり `in` event に載る
- upgrade (DR-0028): daemon が stdin の fd を持たないので、upgrade で転送が途切れる問題は無くなる
- 呼び出し元が stdin と同じ pipe の書き側を CLOEXEC 無しで持ったまま `hyoui run` を起動すると、daemon と子がその書き側も継承し、子に EOF が来ない。hyoui は継承した無関係の fd (3 以降) を閉じない (直接実行で子が同じ fd を継承した時と同じ)
- breaking change: `--stdin-eof` は消える。v1.0 前の方針の範囲

## 実装の当たり所

- `crates/hyoui/src/sys/raw.rs`: `openpty_fork_anchor_exec` / `forkpty_then_exec_legacy` の子側で、fd が渡されていれば fd 0 にそれを dup2 する (無ければ slave)
- `crates/hyoui/src/sys/pty.rs` / `crates/hyoui/src/daemon/session.rs`: spawn に子の stdin を渡す口 (`Session::start_with_child_stdin`)。spawn 後に fd を閉じる
- `crates/hyoui-cli/src/daemonize.rs`: `DaemonizeInit.child_stdin`、fd 0 の CLOEXEC 付き複製と `/dev/null` への置き換え。失敗したら子を spawn せずに終わる (決定 6)
- `crates/hyoui-cli/src/main.rs`: run は非 detached でも stdin を daemon に継承させる。attach は接続前に、fd 0 の `/dev/null` 化と入力端末の選択 (stdin か制御端末の実体、制御端末が無い時だけ出力だけの中継) を行い、失敗したら接続せずに終わる (決定 6)
- `crates/hyoui/src/sys/procstate.rs`: 制御端末の実体のパス (macOS は `proc_pidinfo` の `e_tdev` を `devname(3)` で引く)
- `crates/hyoui/src/client/attach.rs`: 入力の無い中継 (`run_output_only`)、EOF の EOT 経路の削除
- `crates/hyoui/src/cli.rs` / `crates/hyoui-cli/src/completion.rs` / `docs/MANUAL*.md`: `--pty-stdin` の追加と `--stdin-eof` の削除を help / completion / manual で同時に

## 検証要件 (DR-0014 マトリクス)

直接実行と並べた期待 vs 実態を、line-oriented (`cat` / `od -c`) × REPL (`python3 -I` / `bash`) × TUI (`fzf` か `less`、claude) で埋める。加えて:

- バイナリ (0x03 / 0x00) が化けない、改行で終わらない入力でも子が EOF で終わる
- 子の `isatty(0)` が偽で `isatty(1)` が真、`--pty-stdin` では両方真で `hyoui input` が届く (`--detached` の有無の両方)
- daemon が fd を持ち続けない: 子の終了前に書き手が閉じれば子は EOF、子が先に終われば書き手に EPIPE
- `/dev/tty` の無い起動元からの `hyoui run` が出力を中継し、子の exit code を返す
- 決定 6 の 3 つの失敗経路で、文言 (原因と次の行動) と非 0 の終了、子を spawn しない / daemon に接続しないこと

## 関連

- [DR-0019](./DR-0019-run-option-cleanup-and-suspend-policy-placement.md) — run オプション棚卸し (§5 を本 DR が置き換える。§5 以外は有効)
- [DR-0005](./DR-0005-design-philosophy-external-automation.md) / [DR-0014](./DR-0014-transparency-and-empirical-verification.md) — 透過原則と介入 self-check
- [DR-0015](./DR-0015-run-as-fork-plus-attach.md) — run = fork daemon + exec attach (stdin の継承経路)
- [DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) — session anchor (子の制御端末は PTY のまま)
- [DR-0028](./DR-0028-daemon-graceful-upgrade-self-exec.md) — upgrade の self-exec (fd 0 に pipe を残さない理由)
- [DR-0029](./DR-0029-attach-is-a-viewport-ctrl-z-guard.md) — attach は覗き窓、Ctrl+Z ガードは入力端末に効く
- [DR-0039](./DR-0039-webui-terminal-app-rework.md) — gateway からログイン shell を作る時の `--pty-stdin`

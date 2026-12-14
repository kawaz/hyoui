# DR-0043: 子は前景の job として、既定の signal の扱いと空の mask で exec する

- Status: ✅ 実装済 (2026-10-09)。子の exec の前に 6 つの signal (SIGCHLD を除く決定 1 の一覧) を既定に戻し mask を空にすることは kawaz 裁定 (2026-10-09)。SIGCHLD を決定 1 に含めることは kawaz 裁定 (2026-10-14)。決定 5 (RLIMIT_CORE) と決定 6 (daemon 自身の mask) も実装済
- Date: 2026-10-09
- Related: DR-0042 (hyoui は子に対して bash の位置に立つ), DR-0017 (session anchor: 子を daemon と同じ session の foreground pgrp にする), DR-0014 (介入 self-check と検証主義), DR-0005 (透過原則), DR-0015 (run = fork daemon + attach)
- Origin: 呼び出し元で無視・block した signal が子まで届く観測 (2026-10-09、Context)。決定 5 は daemon が下げた `RLIMIT_CORE` が子に届く観測、決定 6 は呼び出し元で block した signal が daemon 自身の mask に残る観測から

## Context

`execve(2)` は、呼び出し元で無視 (SIG_IGN) になっている signal を無視のまま、signal mask もそのまま新しいプログラムに引き継ぐ (handler を張った signal だけが既定に戻る)。hyoui の子は「呼び出し元 → `hyoui run` → daemon → 子」と fork / exec を重ねて起動されるので、途中のどこかで無視・block された設定が子まで届く。

- 対話の bash のコマンド置換 `$(...)` の中は、job control の signal (SIGTSTP / SIGTTIN / SIGTTOU) が無視になる。`I=$(hyoui run --detached -- cat)` で起動した子は ^Z も `kill -TSTP` も効かない
- 非対話の shell で `cmd &` とすると SIGINT / SIGQUIT が無視になる。`sh -c 'hyoui run --detached -- cat &'` の子は SIGINT で終わらない
- hyoui 自身も Rust の runtime が起動時に SIGPIPE を無視にする。呼び出し元が何も変えていなくても、子は SIGPIPE を無視した状態で始まる
- 呼び出し元が block した signal は daemon の mask に残り、子の mask にも残る (SIGTERM を block した呼び出し元から起動すると、子は SIGTERM で終わらない。daemon 自身も `kill -TERM <daemon>` が保留されたまま届かず、graceful shutdown が起きない)

daemon は、daemon のメモリにある lock_token 等の secret を core dump から漏らさないため、`RLIMIT_CORE` を下げる。soft と hard を両方 0 にすると、子はそれを引き継ぎ、hard 0 は子の側で上げ直せない。直接実行した子は呼び出し元の上限で core を出せる (実測: launchd の既定は soft 0 / hard unlimited、hyoui の daemon が起こした子は hard 0)。

子は PTY を制御端末に持つ前景の job として動く (DR-0017)。対話の bash は前景の job を exec する前に、自分が無視にしていた job control とキーボードの signal を既定に戻す。tmux も pane の子の exec の前に、自分が無視・捕捉していた signal (SIGPIPE / SIGTSTP / SIGINT / SIGQUIT / SIGHUP / SIGTERM 等) を既定に戻してから mask を戻す (`proc.c` の `proc_clear_signals` と `spawn.c`)。

## 介入判断 self-check (DR-0014)

- **既存 DR で justify されているか**: DR-0042 で「hyoui は子に対して bash の位置に立ち、bash と同じように配線する」と決めた。本 DR はその配線の対象を signal の扱いと mask に広げる。spawn の構造 (DR-0017) は変えない
- **必然か**: 透過の基準を「端末で起動された時と同じ」に置く。子は PTY を制御端末に持つ対話のプロセスとして起動されるので、端末から起動された前景の job と同じ signal の扱いで始まるのが透過になる。今のままだと ^Z / ^C が効かない、`kill -TERM` で終わらない、の実害が出ている。直接実行で `$(cmd)` とした時に cmd が無視を引き継ぐのは、cmd が端末の前景の job ではないからで、hyoui の子とは立場が違う
- **最小介入か**: 戻すのは、端末の前景の job が既定で受け取る signal (SIGINT / SIGQUIT / SIGTSTP / SIGTTIN / SIGTTOU) と、hyoui 自身が無視にする SIGPIPE と、無視されていると子が自分の子を回収できなくなる SIGCHLD の 7 つと mask だけ。一覧の外の無視 (`nohup` の SIGHUP 等) は `execve` の規定どおり子に引き継ぐ (決定 3)
- **kernel / PTY / shell の再発明でないか**: signal の配送と既定の動作 (停止・終了) は kernel のもの。hyoui は exec の前に扱いを既定にするだけで、signal を中継・合成しない
- **partial state を hyoui の裁量で破棄する介入か**: 該当しない。子の状態を読んで判定するものが無い
- **新 protocol message / cap flag**: 無し
- **既存 DR の未実装**: DR-0042 の対象範囲 (fd と制御端末) は実装済みで、本 DR とは独立
- **決定 6 (daemon 自身の mask) は介入か**: 子への介入ではなく daemon 自身の手入れ。daemon が handler を張ると決めた signal (SIGTERM 等) を受けられる状態にするだけで、子が exec の時点で持つ状態は変えない (子は決定 2 で mask を空にする)
- **決定 5 (RLIMIT_CORE) は新しい介入か**: 新しい介入ではない。子の `RLIMIT_CORE` を、daemon が自分のために下げる前の呼び出し元の値に戻す (= 直接実行と同じ上限で exec させる) 方向で、core dump を止めるための介入が子に漏れていたのを daemon の内側に閉じる。daemon の保護 (soft 0) は変えない

## Decision

### 1. 7 つの signal を既定に戻す

子は exec の前に SIGINT / SIGQUIT / SIGTSTP / SIGTTIN / SIGTTOU / SIGPIPE / SIGCHLD の扱いを既定 (SIG_DFL) にする。anchor 経路 (`openpty_fork_anchor_exec`) とテスト用の legacy 経路 (`forkpty_then_exec_legacy`) の両方で行う。

SIGCHLD を含める理由: 呼び出し元が SIGCHLD を無視にしていると子に引き継がれ、子が自分の子を `wait` で回収できなくなる (POSIX `wait` / `sigaction` (XSH): SIGCHLD が SIG_IGN の時、終わった子は zombie にならず、`wait` は全ての子が終わるまで待ってから ECHILD で失敗する)。shell や make のように子を回収するプログラムが、呼び出し元の事情で壊れる。実測 (2026-10-14): Linux (python:3-slim、kernel 7.0) では、SIGCHLD を無視にした呼び出し元から exec した python の `waitpid` が ECHILD になる。macOS (Darwin 25.5) では exec をまたいで引き継いだ無視は扱いとしては無視のまま見えるが回収は効き、同じ process の中で無視にした時だけ ECHILD になる。OS で効き方が違っても、扱いを既定に戻せばどちらでも回収できる。perl は起動時に無視の SIGCHLD を既定に戻す ("Can't ignore signal CHLD, forcing to default") ので、perl の子だけは呼び出し元の設定に関わらず回収できる。tmux も pane の子の exec の前に SIGCHLD を既定に戻す (`proc_clear_signals`)。既定に戻して困る子は無い (SIGCHLD の既定の動作は無視と同じく何もしないことで、違いは終わった子が zombie として回収を待つことだけ)。

### 2. signal mask を空にする

子は exec の前に signal mask を空にする。fork の前に保存した mask (= daemon の mask で、呼び出し元から引き継いだもの) には戻さない。

### 3. 一覧の外の signal は引き継ぐ

SIGHUP / SIGTERM / SIGALRM 等の無視は、`execve` の規定どおり子に引き継ぐ。`nohup hyoui run -- cmd` の cmd が SIGHUP を無視するのは、直接実行の `nohup cmd` と同じ。daemon が handler を張っている signal は exec で既定に戻る (`execve` の規定)。子はその handler を継承していれば exec の前に既定に戻す (決定 4 の 3。exec 後の状態は変わらない)。

### 4. 子側の順序

fork から exec までの子の手順は次の順にする。どれも async-signal-safe な呼び出しだけで行う。

1. 親から継承した self-pipe の handler を無効にする (`disarm_self_pipe_in_child`)。fork の前に `block_handled_signals` で block した signal は、まだ block のまま
2. (anchor 経路のみ) `setpgid(0, 0)` で新しい pgrp になり、SIGTTOU を一時的に無視して `tcsetpgrp` で自分を foreground にする
3. `RLIMIT_CORE` を呼び出し元の値に戻し (決定 5、`restore_caller_core_limit_for_exec`)、7 つの signal と、親から継承した hyoui の handler (self-pipe / SIGWINCH の handler) が張られた signal を既定に戻してから、mask を空にする (`reset_signals_for_exec`)
4. fd の dup2、chdir、exec

理由:

- 1 を mask を外す前に行う: 外した時点で、block 中に届いていた signal が配送される。disarm の前だと、継承した handler が親の self-pipe に signal 番号を書き、親が自分宛ての signal と誤認する
- 3 で扱いを既定にしてから mask を外す: block 中に届いていた SIGINT / SIGTSTP 等を、exec 後と同じ既定の動作で受ける (無効化した handler に飲み込ませない)
- 継承した hyoui の handler も既定に戻す: 実運用の経路では `Session::start` が serve (handler を張る) より先に子を fork するので継承は起きないが、同じ process で serve を動かした後に spawn する経路 (test 等) では SIGTERM / SIGHUP / SIGUSR1 等の handler が残る。今の handler が hyoui のものかを `sigaction` で確かめて既定にするだけで、exec 後の状態は変わらず、呼び出し元から引き継いだ無視には触れない。前提を文書に残して経路ごとに守らせるより、子側で常に成り立たせる方が単純
- 3 で `RLIMIT_CORE` を mask を外す前に戻す: block 中に届いていた SIGQUIT 等が既定の動作で core を書く時、exec 後と同じ上限で書く
- 3 を 2 の後に行う: SIGTTOU が既定のまま `tcsetpgrp` を呼ぶと、親より先に来た子は background pgrp なので SIGTTOU で止まり、exec に届かない (DR-0017)

### 5. RLIMIT_CORE は呼び出し元の値で exec する

daemon は core dump から secret を漏らさないため `Session::start` で `RLIMIT_CORE` の soft だけを 0 にし、hard は呼び出し元のまま残す。daemon は自分で soft を上げないので、daemon の core は soft 0 で書かれない。下げる前の値 (soft / hard) を process に 1 つ保存し (2 回目以降の呼び出しは保存しない)、子は exec の前に `setrlimit` でその値へ戻す (決定 4 の 3)。`HYOUI_ALLOW_CORE=1` の時は daemon が下げないので、子も何もしない (= そのまま引き継ぐ)。

- hard を下げない理由: hard は非特権では上げ直せないので、daemon が hard を下げると、子が戻すことも、子の中で `ulimit -c` で上げることもできなくなる。soft 0 で daemon の core を止めるには足りる
- 保存を初回に限る理由: 同じ process で `Session::start` を繰り返す経路 (test) で毎回保存すると、2 回目以降は hyoui 自身が下げた 0 を呼び出し元の値と取り違える
- 子側は保存値を atomic で読み、`setrlimit` を 1 回呼ぶだけにする (fork〜exec の区間で alloc も lock もしない)。`setrlimit` は POSIX の async-signal-safe 一覧には無いが、Linux / macOS の libc では syscall 1 回の wrapper で状態を持たない。失敗 (保存した hard を誰かが下げた) は無視し、子は soft 0 のまま exec する (上げすぎる側には倒れない)

### 6. daemon は自分が handler を張る signal の block を外して始める

daemon の process は起動直後 (daemonize の子 `run_daemon_child`、upgrade で再開した子 `run_upgrade_resume_child`)、thread を立てる前に、serve が self-pipe の handler を張る signal (SIGCHLD / SIGTSTP / SIGCONT / SIGTERM / SIGINT / SIGUSR1、`daemon::session::SELF_PIPE_SIGNALS`) の block を外す (`unblock_handled_signals`)。handler を張る一覧と block を外す一覧は同じ定数を見る。

- 外すのは一覧の signal だけで、mask を空にはしない: 一覧の外 (SIGHUP 等) を呼び出し元が block していても、daemon はそれを受けて何かする必要が無い。外して既定の動作 (終了) にすると、呼び出し元が block で避けていた終わり方を daemon に足すことになる
- thread を立てる前に行う: 後から立てる logger / writer の thread も同じ mask を引き継ぐ (process 宛の signal は block していない thread のどれかに届く)
- upgrade で再開した子でも行う: mask は exec をまたいで引き継がれるので、block を外す前の版の daemon から upgrade した時もここで外れる
- web daemon (`hyoui web daemon run` / `supervise`) も同じ扱いにする: 起動直後、thread (tokio の runtime、監督者の accept / signal の thread) を立てる前に、止める合図として受ける SIGTERM / SIGINT (`web_daemon::STOP_SIGNALS`) の block を外す。監督者はこの一覧に self-pipe の handler を張り、`run` は SIGINT で graceful shutdown し SIGTERM は既定の動作で終わる。launchd から起動した時は mask が空なので、効くのは手で起動した時

## 責務外

daemon 自身の signal の扱い (無視・handler) と、決定 6 の一覧の外の signal の mask は本 DR の対象外。

## Rejected alternatives

| 案 | 理由 |
|---|---|
| 今のまま引き継ぐ (透過を「直接実行と同じ」と読む) | 子は端末の前景の job として起動されるのに、^Z / ^C / SIGTERM が効かない。直接実行の `$(cmd)` の cmd とは端末に対する立場が違う |
| 全 signal (1〜NSIG) を既定に戻す | `nohup` の SIGHUP など、呼び出し元が子まで含めて意図した無視を消す。直接実行の `nohup cmd` とずれる |
| mask を呼び出し元のものに戻す | block した呼び出し元から起動すると、子が SIGTERM 等を受け取れない。対話の bash も前景の job を空の mask で起動する |

## Consequences

- `I=$(hyoui run --detached -- cat)` の子が ^Z / `kill -TSTP` で止まり、`sh -c 'hyoui run --detached -- cat &'` の子が SIGINT で終わる
- 子は SIGPIPE が既定で始まる。読み手の去った pipe に書いた子は、端末で直接実行した時と同じく SIGPIPE で終わる
- 呼び出し元が SIGCHLD を無視していても、子 (shell / make 等) は自分の子を `wait` で回収して exit code を得られる
- 呼び出し元が block していた SIGTERM 等は子の mask に残らない
- SIGTERM 等を block した呼び出し元から起動した daemon も、`kill -TERM <daemon>` で graceful shutdown する
- 子は呼び出し元の `RLIMIT_CORE` で始まり、直接実行と同じく core を出せる・`ulimit -c` で上げられる。daemon の core は soft 0 で書かれないまま

## 検証

- unit (legacy 経路): `sys::signal::tests::spawned_child_starts_with_default_signals_and_empty_mask`。test process で SIGCHLD を除く 6 つ + SIGHUP を無視、SIGTERM / SIGUSR2 を block してから `Pty::spawn` し、子の perl に `%SIG` と `sigprocmask` を報告させる。SIGCHLD は test process 全体で無視にすると、その間に終わった他の test の子が自動で回収されて他の test の `waitpid` が ECHILD になるので、別 process の e2e で見る (戻す一覧は両経路で同じ定数 `CHILD_DEFAULT_SIGNALS`)
- e2e (anchor 経路、daemon 経由): `crates/hyoui-cli/tests/child_signal_defaults.rs`。7 つ + SIGHUP を無視・SIGTERM / SIGUSR2 を block した呼び出し元と、何も変えていない呼び出し元 (SIGPIPE が既定になることを見る) の 2 セルを perl の子で見る。SIGCHLD は perl が起動時に既定へ戻してしまうので、別セル `child_resets_sigchld_ignored_by_the_caller` で python の子に扱いと、自分の子を `waitpid` で回収した exit code を報告させる (`CHLD=DFL reap=7`)。本 DR の SIGCHLD を外した版では macOS で `CHLD=IGNORE reap=7` になり fail する (macOS は引き継いだ無視で回収が効くので、扱いの報告で見分ける)
- unit (継承した handler): `sys::signal::tests::reset_drops_inherited_own_handlers_but_keeps_inherited_ignores`。SIGUSR1 に self-pipe の handler、SIGHUP に無視を張って fork し、子で `disarm_self_pipe_in_child` → `reset_signals_for_exec` の後の扱いを見る (SIGUSR1 は既定、SIGHUP は無視のまま)
- e2e (決定 6): `crates/hyoui-cli/tests/daemon_signal_mask.rs`。SIGTERM / SIGHUP を block した perl から `hyoui run --detached` で起動した daemon に `kill -TERM` を送り、ro で handshake した接続が期限内に EOF になる (= daemon が graceful shutdown で終わる)。修正を外した版では期限 (10 秒) まで EOF が来ない
- e2e (決定 6、web daemon): `crates/hyoui-cli/tests/web_daemon_signal_mask.rs`。SIGTERM / SIGINT / SIGHUP を block した perl から起動した `web daemon run` (listen し始めた後) と `supervise` (制御 socket に繋がった後) に `kill -TERM` を送り、期限内に終わる。修正を外した版では期限 (10 秒) まで終わらない
- unit (決定 5、legacy 経路): `daemon::session::tests::session_start_lowers_only_the_core_soft_limit` (daemon の soft 0、hard は呼び出し元のまま) と `session_child_starts_with_the_caller_core_limit` (子の `sh` の `ulimit -c` が保存値と一致)
- e2e (決定 5、anchor 経路): `crates/hyoui-cli/tests/child_core_limit.rs`。呼び出し元の `sh` が soft を上げてから hyoui を exec し、子の `sh` の `ulimit -S -c` / `-H -c` が呼び出し元と一致する。呼び出し元の hard が 0 の環境では `core=0,0` の一致を見るだけになる
- 実機: 対話の bash の `$(...)` から起動した子が `kill -TSTP` で `T+` になる、非対話 sh の `cmd &` から起動した子が SIGINT で終わる (本 DR の変更を外した 0.14.0 ではどちらも `S+` のまま)

### 3 category のマトリクス (DR-0014、実機 2026-10-09、macOS)

呼び出し元は SIGCHLD を除く 6 つの signal を無視にして hyoui を exec する (perl で `$SIG{...}='IGNORE'` してから `hyoui run --detached --pty-stdin -- <app>`、`$(...)` / `cmd &` の代わり)。前景の ^Z は `hyoui input <id> key:C-z` (PTY の line discipline か app 自身が SIGTSTP にする)、外からの signal は子の pid への `kill`。値は 2 秒以内に観測した `ps -o stat` (`gone` は終わった)。0.14.0 は本 DR の変更を含まない版。

| app (category) | 期待 | 0.14.0: ^Z / kill -TSTP / kill -INT | 本 DR: ^Z / kill -TSTP / kill -INT |
|---|---|---|---|
| `vim -u NONE -N` (TUI、alt screen) | ^Z と TSTP で止まる。INT は vim が捕捉して続く | `S+` / `S+` / `S+` | `T+` / `T+` / `S+` |
| `cat` (line-oriented) | ^Z と TSTP で止まる。INT で終わる | `S+` / `S+` / `S+` | `T+` / `T+` / `gone` |
| `python3 -I -q` (REPL) | ^Z と TSTP で止まる。INT は python が捕捉して続く | `S+` / `S+` / `S+` | `T+` / `T+` / `S+` |

python の INT は捕捉されたかも見た: `key:C-c` で 0.14.0 は 2 秒以内に `KeyboardInterrupt` が出ず (無視されている)、本 DR では出る (python が起動時に既定の SIGINT を見て handler を張った)。

## 関連

- [DR-0042](./DR-0042-non-tty-stdin-is-the-childs-fd.md) — hyoui は子に対して bash の位置に立つ (fd と制御端末)
- [DR-0017](./DR-0017-session-anchor-and-suspend-policy.md) — session anchor (子を同じ session の foreground pgrp にする手順)
- [DR-0005](./DR-0005-design-philosophy-external-automation.md) / [DR-0014](./DR-0014-transparency-and-empirical-verification.md) — 透過原則と介入 self-check

//! daemon 1 つ分の session 状態 + 起動ロジック。
//!
//! `Session::start` で:
//! 1. 子 PTY を `Pty::spawn` で起動 (= DR-0017 session anchor: openpty + 手動
//!    fork + execvp。daemon が controlling tty を握り、子は同 session・別 pgrp・
//!    foreground で起動)
//! 2. Unix socket を `UnixSock::listen` で bind (perm 0700 + 親 dir 0700)
//!
//! `Session::serve` が唯一の lifecycle entry point:
//! multi-attach + bounded mpsc + lock/leader + status/tail/wait を担う。

use std::os::fd::AsFd;
use std::sync::{MutexGuard, TryLockError};
use std::time::Instant;

use nix::poll::{PollFd, PollTimeout};
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

use crate::Error;
// DR-0015: OnChildSuspend / OnParentSuspend は daemon 側で使わなくなった
// (= client 側で policy 発動、daemon は新 message を中継するのみ)。
use crate::protocol::ControlMessage;
#[cfg_attr(not(test), allow(unused_imports))]
use crate::protocol::Mode;
use crate::protocol::messages::LeaderNotify;
use crate::scrollback::Scrollback;
use crate::sys::clock::now_unix_ms;
use crate::sys::{
    FdExt, Pty, SelfPipe, UnixSock, install_default, install_self_pipe, poll::PollFlags,
    poll::PollOutcome, poll::poll, pty::Spawned, register_self_pipe,
};

use super::accept::{
    MAX_PENDING_HANDSHAKES, PendingHandshake, process_pending_handshakes, spawn_handshake_worker,
};
use super::control::{ClientFrameOutcome, FrameOrError, handle_client_frame};
use super::lock::{SessionState, elevate_next_leader};
use super::pty::{
    ALIVE_RETRY_INTERVAL, ChildLifecycle, ChildState, ChildTransition, STOPPED_POLL_INTERVAL,
};
use super::reducer::{self, DaemonState, translate};
use super::screen::ScreenState;
use super::{ChildSuspendPolicy, DaemonConfig};
use crate::daemon::broadcast::{
    ClientHandle, ClosingClient, MAX_CLIENTS_PER_DAEMON, advance_closing, broadcast_control,
    broadcast_master_bytes, closing_deadline, drain_closing, flush_clients, flush_until,
    poll_writable, retire_client, send_control, write_closing,
};

/// Send `sig` to the child's whole process group instead of only the
/// session-leader PID, so descendants that the shell may have backgrounded
/// (= grandchildren of the daemon, e.g. `sh -c 'sleep 100 &'`) are not
/// orphaned to `init`/`launchd`.
///
/// DR-0017 session anchor 構造では child は session leader **ではない** が、
/// fork 直後の `setpgid(0, 0)` で **process group leader** (= `pgid == pid`) には
/// なる。よって `kill(2)` with a negative pid (= POSIX `killpg(2)` 相当) は
/// child の pgrp 全体を変わらず狙える。
///
/// Errors are intentionally ignored at most call sites (Drop / finalize),
/// matching `tmux` / `screen` / `abduco` which always treat this as a
/// best-effort terminate. The function still returns the underlying
/// `nix::Result` for tests that need to assert delivery.
/// **前提の検証が必須**: 上記「child は必ず process group leader」は
/// `setpgid(0, 0)` が成功した場合の話で、**失敗しうる** (= fork〜exec 間の race、
/// あるいは anchor 化不可経路)。その場合 child の pgid は **daemon 自身の pgid**
/// のままなので、`kill(-pid)` は自分と同居プロセスを巻き添えにする。
///
/// 実害 (2026-07-26 に Linux コンテナで直接観測): lib test は 1 プロセス内で
/// 複数 daemon を動かすため、1 つの daemon の finalize が
/// `kill_pgrp(SIGTERM)` で **test プロセス自身と兄弟 daemon を撃ち**、無関係な
/// test が `UnexpectedEof("size header")` で落ちていた。production でも
/// 「daemon を起動した shell ごと落とす」事故になりうる。
///
/// よって送る前に「child の pgrp が **自分の pgrp と同一か**」を確認し、同一なら
/// pgrp ではなく **child 単体**に送る (= 自爆回避)。
///
/// 判定を `pgid == child` (= leader か) ではなく `pgid == getpgrp()` (= 自分と
/// 同じ group か) にしているのは意図的: 前者だと「leader ではないが他人の group に
/// 居る child」まで単体送信に落ちてしまい、孫 (= `sh -c '... &'`) が刈り取られず
/// PTY slave を掴んだまま残る → master EOF が来ず daemon が終わらない、という
/// **別の hang** を生む。自爆する場合だけを最小限に切り分ける。
fn kill_pgrp(child: Pid, sig: Signal) -> nix::Result<()> {
    // 単体送信へ落とすのは **自爆になる場合だけ** に限定する。
    //
    // 「child が pgrp leader でない」だけを条件に単体送信へ落とすと、child が
    // 孫を持つケース (= `sh -c '... & '`) で孫が刈り取られず、PTY slave を掴んだまま
    // 生き残る → master EOF が来ず daemon が終わらない、という **別の hang** を生む。
    // よって pgrp 送信は原則維持し、「child の pgrp が自分の pgrp と同じ」= 撃つと
    // 自分と同居プロセスに当たる場合に限って child 単体へ切り替える。
    match nix::unistd::getpgid(Some(child)) {
        Ok(pgid) if pgid == nix::unistd::getpgrp() => kill(child, sig),
        // 自分の pgrp とは別 (= leader でなくても他人の group) → 従来どおり pgrp 送信。
        // 孫まで確実に届く。
        _ => kill(Pid::from_raw(-child.as_raw()), sig),
    }
}

/// `run --until PATTERN` の sliding window scanner。
///
/// 子 PTY master 出力に対し chunk 単位で `feed(&[u8])` を呼ぶ。各 chunk について
/// `(carry + new_bytes)` の連結に対し substring scan を行い、match があれば
/// `true` を返す。次回 chunk のため、carry には新 buf の末尾 `needle.len() - 1`
/// bytes を残す (= needle が境界を跨いでいた場合に次 chunk 開始で確実に拾える)。
///
/// scan 対象は raw byte (= ANSI escape を含む)。strip-ansi 等は本 watcher では
/// 行わない (= `wait --pattern` 経路で strip option を使う設計、本機能は
/// `run` から手早く needle match するための簡易 path)。
struct UntilWatcher {
    needle: Vec<u8>,
    carry: Vec<u8>,
}

impl UntilWatcher {
    fn new(needle: String) -> Self {
        Self {
            needle: needle.into_bytes(),
            carry: Vec::new(),
        }
    }

    /// 新 chunk を投入して match 確認。一致したら true を返す (= 呼出側が
    /// session 終了処理に進む)。一致しなければ carry を更新して false。
    fn feed(&mut self, chunk: &[u8]) -> bool {
        if self.needle.is_empty() {
            return false;
        }
        // (carry + chunk) を scan 対象に組み立てる。
        let mut window: Vec<u8> = Vec::with_capacity(self.carry.len() + chunk.len());
        window.extend_from_slice(&self.carry);
        window.extend_from_slice(chunk);
        // substring scan (= 標準 windows().any() で十分。chunk size 8 KiB
        // × needle 数十 bytes の積で per-iteration コストは数 μs オーダー)。
        let matched = window.len() >= self.needle.len()
            && window
                .windows(self.needle.len())
                .any(|w| w == self.needle.as_slice());
        if matched {
            return true;
        }
        // 次回 chunk のための carry 更新: window の末尾 (needle.len() - 1) bytes
        // を残す (= 境界を跨ぐ partial match を捉えるため)。
        let keep = self.needle.len().saturating_sub(1);
        if window.len() > keep {
            let cut = window.len() - keep;
            self.carry = window[cut..].to_vec();
        } else {
            self.carry = window;
        }
        false
    }
}

// SIGCHLD self-pipe ownership gate (= `sys::signal::SELFPIPE_OWNER_LOCK`).
//
// SIGCHLD disposition + the `SELFPIPE_WRITE_FD` global are process-wide;
// only one owner at a time may install the self-pipe.
// `Session::serve` `try_lock`s this mutex on entry: if acquired, it installs
// the SIGCHLD self-pipe and uses it to wake `poll(2)` on child state
// transitions (= STOP / CONT / exit). If `try_lock` fails (= another owner
// in the same process, e.g. a concurrent serve or a self-pipe test), the
// serve falls back to the legacy 500ms polling path. In that fallback the
// serve_loop caps its `poll(2)` timeout at 500ms (see `cap_poll_timeout`
// usage) and re-polls `ChildLifecycle` on every Timeout wake, so an idle
// child's STOP / exit is still detected within ~500ms instead of blocking
// forever — the only difference from the self-pipe path is detection latency
// (ms vs ~500ms), not correctness.
//
// The guard is held inside `serve()` for the entire lifetime of the loop,
// and is dropped before `SelfPipe::drop` so that `SELFPIPE_WRITE_FD` is
// cleared before the next serve attempts to install its own self-pipe.
use crate::sys::signal::SELFPIPE_OWNER_LOCK as SIGCHLD_SELFPIPE_LOCK;

/// RAII bundle: the owned `SelfPipe` plus the `MutexGuard` that proves we
/// own the slot. Order matters in Drop: `pipe` drops first (clearing the
/// global write-fd atomic), then `_guard` releases the lock. Rust drops
/// struct fields in declaration order, so `pipe` MUST come before `_guard`.
struct SigchldOwner {
    pipe: SelfPipe,
    _guard: MutexGuard<'static, ()>,
}

/// daemon の serve が self-pipe に handler を張る signal。[`acquire_sigchld_selfpipe`] が
/// 張り、[`unblock_handled_signals`] が daemon の起動時に block を外す (= 2 つが同じ一覧を見る)。
///
/// - SIGCHLD: 子の状態変化 (exit / stop / continue) で poll を起こす。これだけは
///   必須で、張れなければ self-pipe を使わず 500ms の polling に落ちる
/// - SIGTSTP: 握り潰す (= daemon を外部の TSTP で止めさせない、DR-0015 §2.3 で軸 2 廃止後の
///   意図的挙動)
/// - SIGCONT: stopped の子の invariant 回復 (DR-0001 軸 1/2 配線)
/// - SIGTERM / SIGINT: graceful shutdown (killpg(SIGTERM) → finalize escalation →
///   SessionExitNotify → socket unlink) に流す。handler が無いと daemon が即死し、子は SIGHUP の
///   巻き添えで死に socket の残骸が残る
/// - SIGUSR1: 隠し upgrade trigger (`kill -USR1 <daemon-pid>` で self-exec、DR-0028 Phase 1)
///
/// SIGCHLD 以外は best-effort (= 張れなくても当該 signal が既定の挙動になるだけ)。
const SELF_PIPE_SIGNALS: [Signal; 6] = [
    Signal::SIGCHLD,
    Signal::SIGTSTP,
    Signal::SIGCONT,
    Signal::SIGTERM,
    Signal::SIGINT,
    Signal::SIGUSR1,
];

/// daemon の起動時に、serve が handler を張る signal ([`SELF_PIPE_SIGNALS`]) の block を外す。
///
/// signal mask は fork と exec をまたいで引き継がれるので、block した呼び出し元 (perl の
/// `sigprocmask`、block したまま exec する supervisor 等) から起動した daemon は、その mask の
/// まま動く。SIGTERM が block されていると `kill -TERM <daemon>` が保留されたまま届かず、
/// graceful shutdown が起きない。daemon は呼び出し元とは別の、自分で signal を受けて動く
/// process なので、自分が受けると決めた signal は受けられる状態で始める。
///
/// 呼ぶのは daemon の process の起動直後 (daemonize の子 / upgrade で再開した子)、thread を
/// 立てる前 (= 後から立てる thread も同じ mask を引き継ぐ)。外すのは一覧の signal だけで、
/// それ以外の block (呼び出し元が SIGHUP 等を block していた) はそのまま残す。子は exec の前に
/// mask を空にするので (DR-0043 決定 2)、ここで残した block は子に届かない。
///
/// # Errors
///
/// `pthread_sigmask` が失敗した場合 (= 引数は正しい set なので通常は起きない)。
pub fn unblock_handled_signals() -> Result<(), Error> {
    crate::sys::unblock_signals(&SELF_PIPE_SIGNALS)
}

/// Attempt to acquire SIGCHLD self-pipe ownership for this serve. Returns
/// `Some` on success (= [`SELF_PIPE_SIGNALS`] will deliver into `pipe`),
/// `None` if either the lock is taken by another concurrent serve in this
/// process or the self-pipe / SIGCHLD sigaction install fails. The `None` path is
/// non-fatal — the caller falls back to the legacy 500ms polling.
///
/// signal handler は signum を 1 byte 書き、serve_loop が drain 時に signum で分岐する
/// (各 signal の役割は [`SELF_PIPE_SIGNALS`])。
fn acquire_sigchld_selfpipe() -> Option<SigchldOwner> {
    let guard = match SIGCHLD_SELFPIPE_LOCK.try_lock() {
        Ok(g) => g,
        Err(TryLockError::WouldBlock) => return None,
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
    };
    let pipe = install_self_pipe().ok()?;
    if register_self_pipe(Signal::SIGCHLD).is_err() {
        // pipe drops here, clearing SELFPIPE_WRITE_FD; guard released too.
        return None;
    }
    for sig in SELF_PIPE_SIGNALS {
        if sig != Signal::SIGCHLD {
            // best-effort: install 失敗時は当該 signal の挙動が default に戻るだけで、
            // SIGCHLD 経路は維持される。
            let _ = register_self_pipe(sig);
        }
    }
    Some(SigchldOwner {
        pipe,
        _guard: guard,
    })
}

/// `SigchldOwner` を drop した後に、[`SELF_PIPE_SIGNALS`] のうち SIGCHLD 以外の
/// disposition を default に戻す helper。`SelfPipe` drop が `SELFPIPE_WRITE_FD` をクリア
/// するので、handler が late delivery で stale fd を触ることはないが、`sigaction` が install
/// されたままだと test 終了後にも process-wide で残留する。clean up を明示する。SIGCHLD を
/// 戻さない理由は呼び出し側 (`Session::serve` の後始末) のコメントを参照。
fn release_suspend_signal_handlers() {
    for sig in SELF_PIPE_SIGNALS {
        if sig != Signal::SIGCHLD {
            let _ = install_default(sig);
        }
    }
}
/// upgrade の self-exec の前に、client の送信 queue に積まれた frame (`upgrade.ack` 等) を
/// 書き終えるのを待つ上限 (DR-0028 §4、DR-0037 段階 4)。全 client で共有する 1 つの deadline
/// で、読まない client が居ても upgrade はこれ以上遅れない。serve_loop が全 client に並行に
/// nonblocking で書くので、読んでいる client の分は負荷下でもこの中で書き終わる。
const UPGRADE_FLUSH_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

use super::tail::{broadcast_tail_end_to_followers, tail_end_reason_from_outcome};

/// daemon 1 つ分の起動済 session。
///
/// `Session` は **`Drop` で子 PTY を graceful に終了する**:
/// - SIGTERM を送って最大 `DROP_TERM_WAIT` (= 500ms) 待つ
/// - 残っていれば SIGKILL
/// - `waitpid(WNOHANG)` で短い loop で reap し zombie を回収
///
/// `serve()` は `inner.take()` で `SessionInner` を取り出して消費するため、正常
/// path ではその後の Drop で `inner == None` となり no-op になる (= 各フィールドは
/// `SessionInner` の destructure 経由で個別に Drop される)。Drop が実質的に発火
/// するのは `Session::start` 後に `serve` を呼ばずに `Session` が drop された
/// ケース (= test 内 panic / 初期化エラー後の early return 等) で、その場合に
/// 子が orphan として残らないようにする。
///
/// Pty/UnixSock は元々独自の Drop を持つため、Session::drop は child Pid の
/// 始末だけを担当する。Drop 中は panic 安全のため全 syscall を `let _ = ...`
/// で error 飲み込む (= panic 中の二重 panic で process abort を避ける)。
#[derive(Debug)]
pub struct Session {
    config: DaemonConfig,
    /// `serve` 経由で消費されると `None` になり、その後の Drop は no-op になる。
    /// `start` 直後は常に `Some`。
    inner: Option<SessionInner>,
    /// DR-0028 Phase 2: upgrade-resume 経路で受け取った scrollback bytes。
    /// `serve` 開始時に `ScreenState::process` に 1 度だけ feed して vt100 状態を
    /// 復元し、Scrollback ring にも push で seed する。通常 `Session::start` 経路
    /// では `None`。
    resume_scrollback: Option<Vec<u8>>,
}

/// `Session` の本体リソース。`Option<SessionInner>` で包むことで `serve` が
/// `take()` で move-out できるようにし、Drop bypass の `unsafe` を不要にする。
#[derive(Debug)]
struct SessionInner {
    pty: Pty,
    child: Pid,
    listener: UnixSock,
}

/// `HYOUI_ALLOW_CORE` env が `"1"` のとき true を返す。
/// `Session::start` で core dump 抑止を skip する opt-out 用 (debug 時のみ想定)。
fn core_dump_allowed_by_env() -> bool {
    core_dump_allowed_value(std::env::var("HYOUI_ALLOW_CORE").ok().as_deref())
}

/// `core_dump_allowed_by_env` のテスト可能化版。
/// `Some("1")` のときのみ true、それ以外 (未設定 / 他の値 / 空文字) は false。
fn core_dump_allowed_value(v: Option<&str>) -> bool {
    matches!(v, Some("1"))
}

impl Session {
    /// 子 PTY を spawn し、Unix socket を bind して session を立ち上げる。
    ///
    /// # Errors
    ///
    /// * `cmd` が空、または argv に NUL を含む → [`Error::Invalid`]
    /// * forkpty / execvp が失敗 → [`Error::Errno`]
    /// * socket parent dir が mode 0700 でない → [`Error::Precondition`]
    /// * 同じ path の socket が既にある (DR-0041 決定 3) → [`Error::SocketExists`]
    /// * bind / listen が失敗 → [`Error::Errno`]
    pub fn start(config: DaemonConfig) -> Result<Self, Error> {
        Self::start_with_child_stdin(config, None)
    }

    /// [`Session::start`] に、子の stdin にする fd を渡す版 (DR-0042)。
    ///
    /// `child_stdin = Some(fd)` なら子の fd 0 を `fd` にする (= 呼び出し元の非 tty stdin を
    /// そのまま渡す。fd 1 / 2 と controlling tty は PTY slave)。`fd` は spawn が返った直後に
    /// 閉じる (= daemon は pipe を持ち続けず、書き手には子が閉じた時点で EPIPE が届く。
    /// upgrade の self-exec にも漏れない)。`None` なら子の stdin も PTY slave。
    ///
    /// `DaemonConfig` に持たせないのは、fd が spawn の 1 回だけで消費される資源で、clone /
    /// upgrade の state に載る設定値と寿命が違うため。
    ///
    /// # Errors
    ///
    /// [`Session::start`] と同じ。
    pub fn start_with_child_stdin(
        config: DaemonConfig,
        child_stdin: Option<std::os::fd::OwnedFd>,
    ) -> Result<Self, Error> {
        use std::os::fd::AsFd as _;
        if config.cmd.is_empty() {
            return Err(Error::Invalid("DaemonConfig::cmd must not be empty"));
        }
        // daemon process は `lock_token` / `HYOUI_LOCK_TOKEN` env 等の
        // secret を memory 上に常駐させる。`panic = "abort"` / SIGSEGV / SIGABRT
        // で core dump が `/cores/...` や `systemd-coredump` に書かれると、
        // 同 UID の他 process / 管理者に secret が leak する。
        // soft を 0 にして抑止する (daemon は自分で soft を上げない)。hard は呼び出し元の
        // まま残し、子は exec の前に soft を呼び出し元の値へ戻す (DR-0043 決定 5)。
        // `HYOUI_ALLOW_CORE=1` 指定時のみ skip して debug できる (= opt-out)。
        // 既存 path に core dump file が残っているケースは touch しない
        // (= これは「次の crash で書かれる」抑止)。
        if !core_dump_allowed_by_env() {
            crate::sys::raw::suppress_core_dump()?;
        }
        // socket を子の spawn より先に bind する: 同じ id の socket が既にある時は
        // (DR-0041 決定 3)、子を起こす前に起動を断る (= 起こしてから殺さない)。listener と
        // name lock の fd は CLOEXEC なので、spawn する子には渡らない。
        let listener = UnixSock::listen(&config.socket_path)?;
        let argv: Vec<&str> = config.cmd.iter().map(String::as_str).collect();
        // bug fix 2026-06-11: 子 PTY を `hyoui run` の起点 cwd で起動する (= 透過性回復、
        // DR-0005)。daemon 自身は daemonize 慣習で chdir("/") 済だが、子 (= claude 等)
        // は起動元 dir で動くべき。`config.cwd` が None (= test 経路や cwd 取得失敗) なら
        // chdir せず daemon の cwd を継承 (= 従来挙動、後方互換)。
        let child_exec = match config.child_exec.as_ref() {
            Some(l) => Some(crate::sys::raw::ChildExec::new(&l.path, &l.env)?),
            None => None,
        };
        let Spawned { pty, child } = Pty::spawn_with(
            &argv,
            config.cols,
            config.rows,
            config.cwd.as_deref(),
            child_exec.as_ref(),
            child_stdin.as_ref().map(|fd| fd.as_fd()),
        )?;
        // 子は fd 0 に dup2 済み。daemon の分はここで閉じる (DR-0042 決定 2)。
        drop(child_stdin);
        // master FD を nonblock にして、POLLHUP 偽陽性 (macOS) で read_some が
        // block するのを防ぐ。read_some は EAGAIN を返す → serve_loop で continue。
        pty.master_fd().set_nonblocking(true)?;
        Ok(Self {
            config,
            inner: Some(SessionInner {
                pty,
                child,
                listener,
            }),
            resume_scrollback: None,
        })
    }

    /// DR-0028 Phase 1: upgrade self-exec 後の新プロセスから呼ぶ復帰用コンストラクタ。
    ///
    /// `master_fd` / `listener_fd` は前 daemon が CLOEXEC を clear した状態で execve
    /// 経由に継承した bind 済 fd。`child` は前 daemon が親子関係を保っていた子 PID
    /// (= exec 前後で PID / PPID は不変、DR-0028 §1)。listener と name lock は
    /// [`UnixSock::resume_inherited`] で組み立てる (= CLOEXEC 復元、lock を持たない
    /// 旧 daemon からの upgrade なら name lock を取り直す)。socket file の unlink 責務は
    /// 通常の `UnixSock::Drop` が担う (= socket path は既存 file を指したまま bind 済)。
    ///
    /// `Pty::master_fd` は fd inheritance で有効だが nonblock 属性は execve でも
    /// 保存されるので (= `F_SETFL` は fd 属性)、Session::start と同じく nonblock
    /// のまま扱う。念のため明示的に set_nonblocking を呼ぶ。
    ///
    /// # Errors
    ///
    /// * `set_nonblocking` 失敗 (= 引き継いだ fd が無効) → [`Error::Errno`]
    pub fn from_upgrade_inherited(
        config: DaemonConfig,
        master_fd: std::os::fd::OwnedFd,
        listener_fd: std::os::fd::OwnedFd,
        lock: Option<nix::fcntl::Flock<std::fs::File>>,
        child: Pid,
    ) -> Result<Self, Error> {
        use crate::sys::FdExt as _;
        let pty = Pty::from_master_fd(master_fd);
        pty.master_fd().set_nonblocking(true)?;
        // DR-0028 §3: 再構築する screen state の寸法は、引き継いだ PTY の実寸にする。
        // 寸法は kernel が PTY に持っている正本なので、引き継ぎ (state file / env) の値では
        // なく master から読む。引き継ぎの `cols` / `rows` は旧 daemon の起動時の値で、
        // その後の leader の resize を含まない。これを使うと、upgrade 直後は次の resize まで
        // screen state (attach 復元の画面、snapshot、handshake の window-size) が実際の PTY と
        // 食い違う。読めない時 (= 引き継いだ fd が端末でない等) と寸法 0 の時は引き継ぎの値の
        // まま進める。
        //
        // Design rationale: `config.cols` / `config.rows` を上書きする。`Session::serve` が
        // screen state をこの値で作るので、復帰経路だけの別 field を足さずに済む。上書き後の
        // 値は「この daemon process が始まった時の寸法」で、通常起動 (`Session::start` が
        // この値で PTY を開く) と同じ意味になる。
        let mut config = config;
        if let Ok((cols, rows)) = pty.window_size()
            && cols > 0
            && rows > 0
        {
            let (cols, rows) = crate::daemon::normalize_size(cols, rows);
            config.cols = cols;
            config.rows = rows;
        }
        let listener = UnixSock::resume_inherited(listener_fd, config.socket_path.clone(), lock);
        Ok(Self {
            config,
            inner: Some(SessionInner {
                pty,
                child,
                listener,
            }),
            resume_scrollback: None,
        })
    }

    /// DR-0028 Phase 2: upgrade-resume 経路で受け取った scrollback bytes を
    /// `Session` に注入する。`serve` 開始時に `ScreenState` へ 1 度だけ feed され、
    /// 同時に byte-base `Scrollback` ring にも push で seed される (= 新プロセスでも
    /// tail queries が pre-upgrade の履歴を見られる)。
    pub fn set_upgrade_scrollback(&mut self, bytes: Vec<u8>) {
        self.resume_scrollback = Some(bytes);
    }

    /// `inner` を `Some` 前提で参照する内部ヘルパ。`start` 直後 〜 `serve` の
    /// `take()` 直前までは必ず `Some`。
    fn inner(&self) -> &SessionInner {
        self.inner
            .as_ref()
            .expect("Session::inner accessed after serve consumed it (bug)")
    }

    /// session 名 (handshake response 用 + status 表示用)。
    pub fn session_id(&self) -> &str {
        &self.config.session_id
    }

    /// 子 PTY の PID。
    pub fn child_pid(&self) -> Pid {
        self.inner().child
    }

    /// listener が bind している socket path。
    pub fn socket_path(&self) -> &std::path::Path {
        self.inner().listener.path()
    }

    /// 子 PTY master fd (= 後の Phase で broadcast/multiplex に使用)。
    pub fn pty(&self) -> &Pty {
        &self.inner().pty
    }

    /// multi-attach 対応の serve loop。
    ///
    /// session の唯一の本流 entry point。複数 client を同時に accept、子 PTY 出力を
    /// 全 client にブロードキャスト、各 client 入力を子 PTY に集約する。各 client は
    /// byte 上限付きの送信 queue を持ち (serve loop が nonblocking で書く、DR-0037 段階 4)、
    /// queue 超過時はその client のみ disconnect する (DR-0008 §8.2)。
    ///
    /// 終了条件:
    /// - 子 PTY が exit → 子 reap → exit code を返す
    /// - `kill` message を受けた → 子に signal → 子 reap → exit code を返す
    ///
    /// MVP 単一-client 構成と挙動を揃えるため、本実装も子が exit した時点で
    /// daemon は終了する。「clients == 0 でも daemon 維持」は v0.2.0+ で
    /// `--keep-running` 等の opt-in で導入する想定。
    pub fn serve(mut self) -> Result<i32, Error> {
        // Drop は `start` 後 `serve` 未呼出のフォールバック専用。
        // serve は正常 path として inner を消費する。`inner.take()` 後は
        // serve の末尾で self が drop されるとき `Session::drop` が呼ばれるが、
        // inner == None で no-op になる (= 各 field は SessionInner の
        // destructure で個別に drop される)。`self.config` は self が drop
        // されるときに通常通り drop される。
        let SessionInner {
            pty,
            child,
            listener,
        } = self
            .inner
            .take()
            .expect("Session::serve called twice or after consumption (bug)");
        let config = &self.config;
        let mut clients: Vec<ClientHandle> = Vec::new();
        // 切断が決まり、送信 queue を書き終えてから close する client (DR-0037 段階 4)。
        // upgrade の execve 失敗で serve_loop に再突入しても続きを書けるよう serve が持つ。
        let mut closing: Vec<ClosingClient> = Vec::new();
        let mut next_client_id: u64 = 0;
        let mut state = SessionState::default();
        // DR-0019 Update: on-child-suspend policy は runtime 変更可能 (= `hyoui set`)。
        // 起動時 config 値で初期化し、以降は SessionState 内の atomic を正本とする。
        state.init_child_suspend_policy(config.on_child_suspend);
        let mut scrollback = Scrollback::new(config.scrollback_bytes);
        // DR-0013 Phase B: daemon が screen state の正本を保持する。
        // 子 PTY bytes は本 state に流し込んでから broadcast / wait / tail に
        // 配る。attach 復元時は `build_attach_redraw` で生成した sequence を
        // 新 client に送る。
        //
        // `screen_input_log_bytes` で primary buffer 用 input log の容量を渡し、
        // resize 時の replay 救済策 (DR-0013 §7) を有効化する。byte-base scrollback
        // (= `Scrollback`) と rows-base scrollback (= vt100 内蔵 ring) は責務分離方針
        // のため両者は別 layer として並存し、rows-base 側は
        // `config.screen_vt100_scrollback_rows` で容量を指定する (= DR-0013 §8 Update
        // 配線、Phase C スコープの「scrollback 内蔵 ring を必要時に配線」を本タスクで
        // 実施)。
        let mut screen_state = ScreenState::with_input_log_capacity(
            config.rows,
            config.cols,
            config.screen_vt100_scrollback_rows,
            config.screen_input_log_bytes,
        );
        // DEC sync update 同期中に attach が発生した場合の deferred redraw 用。
        // sync が終了するまで redraw 送信を保留し、次の iteration で flush する
        // (DR-0013 §6 + alacritty `event_loop.rs:166` pattern)。
        let mut pending_redraws: Vec<u64> = Vec::new();

        // DR-0028 Phase 2: upgrade-resume で受け取った scrollback bytes を
        // ScreenState + Scrollback ring に再 feed する。screen dump が exec 跨ぎ
        // で pre-upgrade 相当を再現できるようにするため (= DR-0028 §3 gate)。
        // Scrollback ring への seed は 1 chunk (= 現在時刻) にまとめる (= 元の
        // chunk 単位 timestamp は失われるが tail の since 系は現在時刻起点で動く)。
        if let Some(bytes) = self.resume_scrollback.take()
            && !bytes.is_empty()
        {
            let n = bytes.len();
            let t0 = std::time::Instant::now();
            screen_state.process(&bytes);
            let feed_us = t0.elapsed().as_micros();
            crate::daemon_log!(
                "hyoui: upgrade-resume scrollback re-feed: {n} bytes in {feed_us} µs \
                 (= vt100 parser reconstruction, DR-0028 Phase 2)"
            );
            scrollback.push(std::time::Instant::now(), bytes);
        }

        // Try to acquire process-wide SIGCHLD self-pipe ownership.
        // The `Some` branch installs SIGCHLD → self-pipe so `poll(2)` wakes
        // immediately on child STOP/CONT/exit (= 500ms latency → ~ms).
        // The `None` branch falls back to the legacy ChildLifecycle polling
        // (correct, just slower transition detection) when another serve
        // already owns the slot in the same process (typically only happens
        // in concurrent test runs).
        let sigchld_owner = acquire_sigchld_selfpipe();

        // `--debug-dump=<path>` で子 PTY からの raw bytes を
        // append-only で file に書き出す。daemon process が直接 open / write し、
        // failure 時は daemon のログに warn 1 行だけ出して dump を諦める (= session は止めない)。
        let mut debug_dump_file: Option<std::fs::File> =
            config.debug_dump_path.as_ref().and_then(|p| {
                match std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                {
                    Ok(f) => Some(f),
                    Err(e) => {
                        crate::daemon_log!(
                            "hyoui: --debug-dump open 失敗 (= path: {p:?}): {e} (dump 無効化)"
                        );
                        None
                    }
                }
            });

        // DR-0028 §2/§5 (Phase 3): `UpgradeRequested` は pre-check 失敗 or execve 直接失敗時に
        // 旧 serve_loop に再突入する (= §5.1 pre-check fallback + §5.2 execve fallback)。
        // pty / listener / sigchld_owner を mutable にして、execve 失敗時の fd 再パッケージを
        // ループ内で再バインドできるようにする。
        let mut pty = pty;
        let mut listener = listener;
        let mut sigchld_owner = sigchld_owner;
        let outcome = loop {
            let o = serve_loop(
                &pty,
                child,
                &listener,
                &mut clients,
                &mut closing,
                &mut next_client_id,
                config,
                &mut state,
                &mut scrollback,
                &mut screen_state,
                &mut pending_redraws,
                sigchld_owner.as_ref().map(|o| &o.pipe),
                debug_dump_file.as_mut(),
            );
            if !matches!(o, RelayOutcome::UpgradeRequested) {
                break o;
            }
            // pre-check (= DR-0028 §5.1): 存在 / 実行 bit / 所有 UID を検査。
            // DR-0028 Phase 3: protocol handler が `upgrade.request.binary_path` を
            // 指定していれば `state.take_upgrade_target()` から取り出す (= env 経由
            // ではなく SessionState 経由でデータを渡す、multi-thread 動作中の env
            // 書き換えを回避)。指定無し / SIGUSR1 経路では従来通り env / current_exe
            // ベースの precheck を使う。
            let exe_path_result = if let Some(explicit) = state.take_upgrade_target() {
                // handler で既に precheck 済のはずだが serve_loop まで来る間に環境が
                // 変わる (= file 削除 / permission 変更) 可能性への defense-in-depth
                // として再検査する。
                super::upgrade::precheck_path(&explicit).map(|_| explicit)
            } else {
                super::upgrade::precheck_upgrade_target()
            };
            let exe_path = match exe_path_result {
                Ok(p) => p,
                Err(msg) => {
                    // pre-check 失敗 → 旧続行 (§5.1)。lifecycle record に痕跡を
                    // 残し、upgrade_pending を解除してから outer loop で serve_loop 再起動。
                    // fd も socket も clients も scrollback も screen_state もそのまま。
                    crate::daemon_log!(
                        "hyoui: upgrade pre-check failed, continuing old serve: {msg}"
                    );
                    state.record_registry.push_lifecycle(
                        super::record::LifecycleEvent::SessionTerminatedByCondition {
                            reason: format!("upgrade-precheck-failed: {msg}"),
                            ts_unix_ms: now_unix_ms(),
                        },
                    );
                    state.clear_upgrade_pending();
                    continue;
                }
            };
            // 通過 → self-exec 経路。client に積んだ frame (upgrade.ack を含む) は、
            // serve_loop が UpgradeRequested を返す前に書き終えている (= 送信 queue が空になるのを
            // `UPGRADE_FLUSH_BUDGET` を上限に見届ける state、DR-0028 §4 / DR-0037 段階 4)。
            // sigchld_owner を先に drop し (= 新 process init
            // 前に global SELFPIPE_WRITE_FD を必ずクリアする)、perform_self_exec へ。
            // 成功時は戻らず (execve)、失敗時は PerformSelfExecOutcome が返る。
            let taken = sigchld_owner.take();
            drop(taken);
            let scrollback_bytes = scrollback.last_n_bytes(scrollback.total_bytes());
            match super::upgrade::perform_self_exec(
                pty,
                listener,
                child,
                config,
                scrollback_bytes,
                &config.daemon_boot_id,
                &exe_path,
            ) {
                super::upgrade::PerformSelfExecOutcome::PrepFailed(err) => {
                    // pty / listener は perform_self_exec 内で drop 済 (socket unlink 済)。
                    // session-fatal error として caller に戻す。
                    crate::daemon_log!(
                        "hyoui: upgrade prep failed (state file write etc.); session ending: {err}"
                    );
                    return Err(err);
                }
                super::upgrade::PerformSelfExecOutcome::ExecFailed {
                    pty: p,
                    listener: l,
                    child: c,
                    error,
                } => {
                    // §5.2 fallback: CLOEXEC 復元 + fd 再パッケージ済。旧 serve_loop に
                    // 再突入して session 継続。sigchld_owner も再取得。
                    crate::daemon_log!(
                        "hyoui: upgrade execve failed (post-precheck), resuming old serve: {error}"
                    );
                    state.record_registry.push_lifecycle(
                        super::record::LifecycleEvent::SessionTerminatedByCondition {
                            reason: format!("upgrade-execve-failed: {error}"),
                            ts_unix_ms: now_unix_ms(),
                        },
                    );
                    state.clear_upgrade_pending();
                    pty = p;
                    listener = l;
                    debug_assert_eq!(c.as_raw(), child.as_raw());
                    sigchld_owner = acquire_sigchld_selfpipe();
                    continue;
                }
            }
        };

        // Drop the SIGCHLD self-pipe explicitly before any further cleanup so
        // the global `SELFPIPE_WRITE_FD` is cleared and a subsequent serve in
        // the same process can claim the slot. self-pipe が消えた後は SIGTERM /
        // SIGINT / SIGTSTP / SIGCONT handler が走っても write skip (= no-op) なので、
        // handler disposition (= SIG_DFL への復帰) は shutdown シーケンス完了後まで
        // 据え置く (= 下記 `release_suspend_signal_handlers` 参照)。
        let had_owner = sigchld_owner.is_some();
        drop(sigchld_owner);

        // tail follow subscriber へ TailEnd を 1 発投げてから cleanup する。
        // 終了理由の導出 (= ChildExited / ClientCancel / Error は送らない) と
        // 一括 best-effort 送信は tail.rs の helper に委譲。
        if let Some(reason) = tail_end_reason_from_outcome(&outcome) {
            broadcast_tail_end_to_followers(&clients, reason);
        }

        // cleanup (serve_loop を抜けた後の終了処理。loop 内の state 化は DR-0037 段階 6):
        // 1. 子の最後の出力を含め、全 client の送信 queue を書き終えるまで最大
        //    `DRAIN_BUDGET` 待つ (`poll(POLLOUT)` で待ち、client に並行に書く。読まない client が
        //    居ても他の client の分は同じ時間内に書き終わり、全体も `DRAIN_BUDGET` で打ち切る)
        // 2. session.exit.notify を積んで、同じく `DRAIN_BUDGET` まで書き終えるのを待つ
        // 3. 残った client を closing に移し、closing 全体が close されるまで書く
        //    (= 各自 `CLOSE_FLUSH_TIMEOUT` まで)
        const DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);
        flush_until(&clients, Instant::now() + DRAIN_BUDGET);

        // DR-0015 §2.1: 子 PTY exit を契機に session.exit.notify を **全 attached
        // client に cap-aware broadcast**。buffer drain (= 上の flush) の
        // 後で送ることで、子最後の出力 + exit notify が前後する order を保証する。
        // outcome から exit_status を組み立て、cap `session-exit-v1` を持つ client
        // にだけ届く (= 旧 client は skip、未対応 client への decode error 回避)。
        let exit_code = finalize_child(child, &outcome)?;
        {
            use crate::protocol::messages::SessionExitNotify;
            let notify = ControlMessage::SessionExitNotify(SessionExitNotify {
                exit_status: exit_code,
                signal: None, // finalize_child 結果は 128+signum 数値化済、signal name は補足
            });
            let _overflow = crate::daemon::broadcast::broadcast_control_with_cap(
                &mut clients,
                &notify,
                "session-exit-v1",
            );
            // 送信後の overflow は client 切断扱いだが、ここは shutdown 直前なので無視。

            // 終端 drain: SessionExitNotify を書き終えるまで待つ。これをしないと、直後の
            // close で client が SessionExitNotify を読む前に EOF を観測する race が起きる
            // (client は socket EOF を `ConnectionLost` (= 非 0 exit) として扱うため、
            // 子の正常 exit code を返すべき場面で exit 9 が漏れる)。
            flush_until(&clients, Instant::now() + DRAIN_BUDGET);
        }
        for ch in clients.drain(..) {
            retire_client(&mut closing, ch);
        }
        drain_closing(&mut closing);

        // DR-0015 (linger pattern): 子 exit 直後に socket を即 unlink すると、
        // run の親 attach (= exec attach pattern) が間に合わずに ENOENT で失敗する
        // race が発生する (= 短命子 /bin/echo 等)。tmux / abduco 流の「子 exit 後も
        // 短時間 attach 待ち」を実装。linger 期間 (= 2 秒) listener から 1 client だけ
        // accept + handshake + SessionExitNotify 送信して終了。
        //
        // attach が来なくても linger 期間経過で socket close + daemon exit。既存 client
        // が attach 済の場合も 2 秒延長されるが、SessionExitNotify は既に broadcast 済
        // なので linger 中の通常 attach に対しても同じ exit_status を送る。
        if matches!(outcome, RelayOutcome::ChildExited(_)) {
            linger_for_late_attach(&listener, config, exit_code, &mut screen_state);
        }

        // DR-0037 段 2: logger を止めてから listener と name lock を手放す。`hyoui kill --wait`
        // が daemon の終わりを見届けた時には、ログは書き終わり、空のログは消えている
        // (= 戻りは最大 `SHUTDOWN_TIMEOUT` 遅くなる)。logger の無い process では何もしない。
        crate::log::shutdown(crate::log::SHUTDOWN_TIMEOUT);
        drop(listener);

        // DR-0001 軸 1/2 配線で install した SIGTSTP / SIGCONT / SIGTERM / SIGINT
        // handler を default に戻す。**socket unlink (= drop(listener)) を含む shutdown
        // シーケンス完了後**まで遅延させるのが要点。
        //
        // 早すぎる SIG_DFL 復帰は危険: SIGTERM/SIGINT 経路の shutdown は
        // killpg(SIGTERM) → finalize_child の escalation (最長 ~7s) → SessionExitNotify
        // broadcast → drain → socket unlink と続く。この間に 2 発目の SIGTERM が来た時
        // (= OS shutdown は TERM → 猶予 → 再 TERM が普通)、handler を既に SIG_DFL に
        // 戻していると daemon が即死し、escalation も socket unlink もすっ飛ぶ
        // (= child 巻き添え + socket 残骸)。handler を据え置けば 2 発目以降は
        // self-pipe write skip の no-op で握り潰され、shutdown シーケンスが完走する。
        //
        // SIGCHLD は既存の self-pipe 配線と整合するため install_default はしない
        // (= test 終了後に同 disposition が残留することを許容、handler 自体は
        // SELFPIPE_WRITE_FD == -1 で write skip するため副作用なし)。
        if had_owner {
            release_suspend_signal_handlers();
        }

        match outcome {
            RelayOutcome::ChildExited(_) | RelayOutcome::ClientDetachedOrKilled => Ok(exit_code),
            RelayOutcome::Error(e) => Err(e),
            // UpgradeRequested は上の分岐で早期 return 済 (= 通常 shutdown を迂回)。
            // 型上の網羅性のため到達不能 arm を書く。
            RelayOutcome::UpgradeRequested => unreachable!("UpgradeRequested handled above"),
        }
    }
}

/// DR-0015: 子 PTY exit 後に短時間 attach を待つ linger helper。
///
/// `Session::serve` が `ChildExited` を観測した後、socket を即 unlink せず最大
/// `LINGER_DURATION` (= 2 秒) listener から accept + handshake を継続する。
/// 1 client が handshake 完了したら `SessionExitNotify` を送って即 break。
/// timeout なら何もせず終了 (= 既存挙動と同じく socket close)。
fn linger_for_late_attach(
    listener: &UnixSock,
    config: &DaemonConfig,
    exit_status: i32,
    screen_state: &mut ScreenState,
) {
    use crate::daemon::accept::{process_pending_handshakes, spawn_handshake_worker};
    use crate::protocol::messages::SessionExitNotify;

    const LINGER_DURATION: std::time::Duration = std::time::Duration::from_secs(2);
    const POLL_TIMEOUT_MS: u16 = 50;

    let deadline = Instant::now() + LINGER_DURATION;
    let mut pending_handshakes: Vec<PendingHandshake> = Vec::new();
    let mut next_client_id: u64 = 0;
    let mut clients: Vec<ClientHandle> = Vec::new();
    let mut state = SessionState::default();
    // DR-0025 Phase 2-α2: linger 中の attach 経路用。linger は既存 client が
    // 全て消えた後の受付なので lock は常に空 (= 旧 SessionState::default() の
    // lock 空と同じ)。linger の Serve lifecycle 統合は Phase 4。
    let mut linger_daemon_state = super::reducer::DaemonState::default();
    let mut overflow_ids: Vec<u64> = Vec::new();
    let mut pending_redraws: Vec<u64> = Vec::new();
    // handshake で拒否した接続 (error を書き終えてから close する)。
    let mut closing: Vec<ClosingClient> = Vec::new();

    loop {
        if Instant::now() >= deadline {
            break;
        }
        advance_closing(&mut closing, Instant::now());

        // poll: listener (= 新 attach) + pending handshake 完了通知 (= mpsc は fd-poll
        // できないので短い timeout で try_recv)
        let listener_fd = listener.as_fd();
        let mut poll_fds: Vec<PollFd> = vec![PollFd::new(listener_fd, PollFlags::POLLIN)];
        let _ = poll(&mut poll_fds, PollTimeout::from(POLL_TIMEOUT_MS));

        let listener_revents = poll_fds[0].revents().unwrap_or(PollFlags::empty());
        drop(poll_fds);

        // 新 attach の accept
        if listener_revents.contains(PollFlags::POLLIN)
            && clients.len() < MAX_CLIENTS_PER_DAEMON
            && pending_handshakes.len() < MAX_PENDING_HANDSHAKES
            && let Ok(pending) = spawn_handshake_worker(listener, config)
        {
            pending_handshakes.push(pending);
        }

        // 完了済 handshake を回収
        process_pending_handshakes(
            &mut pending_handshakes,
            config,
            &mut next_client_id,
            &mut clients,
            &mut state,
            &mut linger_daemon_state,
            &mut overflow_ids,
            screen_state,
            &mut pending_redraws,
            &mut closing,
        );

        // 1 client でも attach 完了したら SessionExitNotify を送って break。
        if !clients.is_empty() {
            // handshake.response を書き終えてから SessionExitNotify を積む (= 応答と exit 通知を
            // この順で、間を空けて client に届ける)。
            flush_until(
                &clients,
                Instant::now() + std::time::Duration::from_millis(500),
            );

            let notify = ControlMessage::SessionExitNotify(SessionExitNotify {
                exit_status,
                signal: None,
            });
            let _ = crate::daemon::broadcast::broadcast_control_with_cap(
                &mut clients,
                &notify,
                "session-exit-v1",
            );
            // 終端 drain: SessionExitNotify を書き終えるまで待つ (= CI race 緩和、1000ms)
            flush_until(
                &clients,
                Instant::now() + std::time::Duration::from_millis(1000),
            );
            for ch in clients.drain(..) {
                retire_client(&mut closing, ch);
            }
            break;
        }
    }
    drain_closing(&mut closing);
}

/// `Session` の Drop は `start()` 後に `serve` を呼ばずに drop された
/// ケース (= test panic、初期化失敗後 early return 等) で子 PTY が orphan として
/// 残らないようにする。
///
/// `serve()` は `self` を destructure で消費するため、正常 path で走った後は
/// この Drop は呼ばれない (= 各フィールドが個別に Drop)。
///
/// 手順:
/// 1. SIGTERM を送って graceful 終了を要求
/// 2. 最大 `DROP_TERM_WAIT` ミリ秒、5ms 刻みで `waitpid(WNOHANG)` poll
/// 3. まだ alive なら SIGKILL → 再 reap
///
/// panic 安全: Drop 内では panic を起こさないよう、syscall は全て `let _ = ...`
/// で error を握り潰す。既に panic 中に Drop が走ると二重 panic で process
/// abort になるため、ここで panic を新たに発生させないことが必須。
impl Drop for Session {
    fn drop(&mut self) {
        use nix::sys::wait::{WaitPidFlag, WaitStatus};

        /// SIGTERM 送信後に graceful 終了を待つ最大時間。
        const DROP_TERM_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
        /// reap poll 間隔。短いほど CPU 寄り、長いほど drop 自体が遅延。
        const REAP_POLL: std::time::Duration = std::time::Duration::from_millis(5);

        // `inner` が `None` なら `serve` が正常 path で消費済み (= 子 reap は
        // `finalize_child` 経由で完了済) なので no-op。`Some` のときだけ
        // fallback の SIGTERM → SIGKILL reap を行う。
        let Some(inner) = self.inner.as_ref() else {
            return;
        };
        let child = inner.child;

        // 1. 既に reap 済か確認 (WNOHANG)。reap 済なら何もしない。
        match waitpid(child, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => { /* alive: 続行 */ }
            Ok(WaitStatus::Exited(_, _)) | Ok(WaitStatus::Signaled(_, _, _)) => {
                // 既に終了して reap 済 (or 今 reap)。何もしない。
                return;
            }
            Ok(_) => { /* Stopped/Continued/ptrace 等: SIGTERM を試す */ }
            Err(nix::errno::Errno::ECHILD) => {
                // 既に他の waitpid で reap 済 (= serve/run の destructure 後では
                // 起こり得ないが、外部 reaper 経由のテスト等に対する防御)。
                return;
            }
            Err(_) => { /* 何らかの transient error。SIGTERM を試す */ }
        }

        // 2. SIGTERM を送る。child が既に exit 済なら ESRCH で失敗 → 無視。
        // process group (= setsid 済の子 + その子孫) 全体に届かせる。
        let _ = kill_pgrp(child, Signal::SIGTERM);

        // 3. graceful wait loop。reap できたら return、timeout したら SIGKILL。
        let deadline = std::time::Instant::now() + DROP_TERM_WAIT;
        loop {
            match waitpid(child, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => {}
                Ok(WaitStatus::Exited(_, _)) | Ok(WaitStatus::Signaled(_, _, _)) => return,
                Ok(_) => {}
                Err(nix::errno::Errno::ECHILD) => return,
                Err(_) => return, // 致命 error は飲み込んで脱出 (panic 禁止)
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(REAP_POLL);
        }

        // 4. SIGKILL → 短い loop で reap。
        // SIGTERM 同様 process group 全体に向ける。
        let _ = kill_pgrp(child, Signal::SIGKILL);
        let kill_deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        loop {
            match waitpid(child, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => {}
                Ok(_) => return,
                Err(_) => return,
            }
            if std::time::Instant::now() >= kill_deadline {
                // 諦める。zombie が残る可能性はあるが、Drop で長時間 block しない
                // ことを優先 (= test の hang 防止)。
                return;
            }
            std::thread::sleep(REAP_POLL);
        }
    }
}

/// DR-0013 §6 Phase A: DEC sync update 終了で `pending_redraws` を flush する。
///
/// `screen_state.sync_in_progress()` が false に戻った瞬間、保留中の client_id に
/// 対して attach の最初の redraw を積む (queue の上限の判定はしない、
/// `accept::send_initial_attach_redraw`)。
fn flush_pending_redraws_if_sync_over(
    clients: &[ClientHandle],
    screen_state: &ScreenState,
    pending_redraws: &mut Vec<u64>,
) {
    if screen_state.sync_in_progress() || pending_redraws.is_empty() {
        return;
    }
    // sync が解けた → 全 pending を flush する
    let ids: Vec<u64> = std::mem::take(pending_redraws);
    for id in ids {
        if let Some(ch) = clients.iter().find(|c| c.id == id) {
            super::accept::send_initial_attach_redraw(ch, screen_state);
        }
        // client が既に居ない場合は黙って drop (= overflow 経路で先に切られた等)
    }
}

/// DR-0001 軸 2 + invariant 回復: self-pipe から drain した signal byte 列を
/// 走査し、SIGTSTP / SIGCONT に対応する policy を発火する。
///
/// - **SIGTSTP** (= 親 daemon が外部から `kill -TSTP <pid>` 等で suspend 要求):
///   `OnParentSuspend` に従い、`Transparent` なら子 pgrp に SIGSTOP を投げて
///   から親自身に `raise(SIGSTOP)`、`Decouple` なら親だけ `raise(SIGSTOP)`。
///   `raise(SIGSTOP)` は kernel に処理させるため、handler 内ではなく serve_loop
///   コンテキスト (= 同期 path) で呼ぶ。
/// - **SIGCONT** (= 外側 `fg` 等で親が再開した):
///   DR-0001 §invariant 回復ルール: 子が STOPPED なら `killpg(child, SIGCONT)`
///   を送って復帰させる (= 「親 fg かつ子 stop」禁則の論理的解消)。
///
/// SIGCHLD バイトは本 helper では処理しない (= caller 側で `lifecycle.poll_with_transition`
/// を介して transition 判定 → `handle_child_transition` に流す)。
///
/// 戻り値 `Some(RelayOutcome)` は serve_loop を即時終了させる場合 (= SIGTERM / SIGINT
/// の graceful shutdown。受信時に child pgrp へ SIGTERM を送り、
/// `RelayOutcome::ClientDetachedOrKilled` を返して `--until` match と同じ
/// finalize escalation (CONT+TERM → grace → KILL) → SessionExitNotify broadcast →
/// socket unlink 経路に乗せる)。
/// `handle_suspend_signals` の SIGCONT 経路で使うフォールバック判定。
///
/// 「daemon STOPPED 中に child が STOP → daemon に CONT」順序では SIGCHLD と
/// SIGCONT が同一 drain batch に入り、本判定の時点ではまだ child の Stopped
/// transition が `ChildLifecycle::poll_with_transition` に消費されていない (=
/// `is_stopped()` latch が false)。この window では transition がまだ kernel の
/// wait queue に残っているので、wait queue を直接覗けば Stopped が分かる。
/// `ChildLifecycle` の latch state はここでは更新しない (= 報告は残るので、後段の poll が
/// 拾って latch を立てる)。
///
/// Stopped 以外 (= Alive / Exited / error) は false を返す。
///
/// 報告は `WNOWAIT` で覗くだけで消費しない ([`crate::sys::procstate::has_unreaped_stop`])。
/// 消費する `waitpid` で確かめると、この確認と子の終了が重なった時に終了の報告を取って
/// 捨ててしまい、serve_loop の後段の `waitpid` が ECHILD になって子を見失う (= 子が
/// 生きている扱いのまま master の EOF を読み続け、daemon が終わらない)。覗くだけなので、
/// 停止の報告も後段の `poll_with_transition` がそのまま拾って latch を立てる。
fn child_is_stopped_via_waitpid(child: Pid) -> bool {
    crate::sys::procstate::has_unreaped_stop(child.as_raw())
}

/// DR-0015 §2.3: 軸 2 (= 親 hyoui 自身の外部 SIGTSTP 経路) は廃止。
///
/// 新構成では daemon process は常駐し、attach client process が外部 SIGTSTP を
/// 受けて止まっても daemon は影響を受けない (= 別 process、socket は close されず
/// 単に「その client が応答しなくなる」だけ)。よって daemon が自身に SIGTSTP を
/// 受け取って処理する経路は本来不要。
///
/// ただし daemon 自身が `--detached` で fork され session leader として動く時、
/// 親 (= attach client) からの SIGTSTP/SIGCONT は届かない (= 別 process group)。
/// 残るのは「外部から `kill -TSTP <daemon-pid>` で daemon を直接止める」case のみで、
/// daemon は SIGTSTP の self-pipe handler を登録しているため **STOPPED に入らず
/// signal を握り潰す** (= 常駐 anchor を外部 TSTP で止めさせない意図、実機確認済み)。
///
/// よって本 helper は SIGCONT 経路 (= daemon 自身が SIGCONT で復帰した時の子の
/// invariant 回復) と SIGTERM / SIGINT (= graceful shutdown) を扱う。SIGTSTP 経路は
/// handler 登録を維持しつつ何もしない (= 握り潰す。register をやめると kernel
/// default の STOPPED に戻るため、登録は意図的に残す)。
fn handle_suspend_signals(
    drained: &[u8],
    child: Pid,
    _config: &DaemonConfig,
    lifecycle: &ChildLifecycle,
    state: &SessionState,
) -> Option<RelayOutcome> {
    for &b in drained {
        let sig_i32 = b as i32;
        if sig_i32 == Signal::SIGCONT as i32 {
            // 外部 `kill -CONT <daemon-pid>` で daemon が再開した時、子が STOPPED
            // なら一緒に起こす (= 防衛策、軸 2 廃止後も「daemon だけ動いて子 STOP」
            // 状態を残さない)。
            //
            // ここで自前 `waitpid(WUNTRACED)` を呼んで
            // stopped 判定すると **不発する**。child の Stopped transition は SIGCHLD
            // 経由で既に `lifecycle.poll_with_transition` が消費済で、再度 waitpid を
            // 呼んでも `StillAlive` が返る (= kernel は Stopped transition を一度しか
            // 報告しない)。そのため latch 済の `lifecycle.is_stopped()` を参照する。
            //
            // ただし latch だけでは「daemon STOPPED 中に child が STOP → daemon に
            // CONT」を取りこぼす。この順序では SIGCHLD (child STOP) と SIGCONT
            // (daemon) が同一 drain batch に入り、serve_loop は本 helper を
            // `poll_with_transition` より **先** に呼ぶため、ここに来た時点ではまだ
            // Stopped transition が消費されておらず `is_stopped()` は false (= latch
            // 未設定)。この window だけ、Stopped transition がまだ kernel の wait
            // queue に残っている (= poll 未実行) ので、wait queue を消費せずに覗けば
            // **当該ケースに限り** Stopped が分かる (= 報告は後段の
            // `poll_with_transition` がそのまま拾う)。
            //
            // Design rationale: latch (= 通常ケース) と wait queue の覗き見フォールバック
            // (= 同一 batch ケース) の両建てで両ケースをカバーする。drain を poll の
            // 後ろへ移す案より既存 serve_loop 構造への影響が小さい (= drain → poll の
            // 順序、SIGTERM/SIGINT 処理位置を変えずに済む)。覗き見は
            // `lifecycle` の latch state を更新しない (= &ChildLifecycle のまま)。報告を
            // 消費しないので、子の終了と重なっても終了の報告は後段の waitpid に残る。
            if lifecycle.is_stopped() || child_is_stopped_via_waitpid(child) {
                let _ = kill_pgrp(child, Signal::SIGCONT);
            }
        } else if sig_i32 == Signal::SIGUSR1 as i32 {
            // DR-0028 Phase 1: SIGUSR1 = 隠し upgrade trigger。record に痕跡を残し、
            // upgrade.request の受理と同じく upgrade 待ちの state を立てる。serve_loop は
            // 次の周回の冒頭で、client に積んだ frame を書き終えてから (DR-0028 §4)
            // `UpgradeRequested` を返し、`Session::serve` が self-exec 経路に飛ぶ。
            // **child は殺さない / socket は unlink しない** (= 新プロセスに fd を継承させる)。
            state.record_registry.push_lifecycle(
                super::record::LifecycleEvent::SessionTerminatedByCondition {
                    reason: "upgrade-request".to_string(),
                    ts_unix_ms: now_unix_ms(),
                },
            );
            state.set_upgrade_pending();
        } else if sig_i32 == Signal::SIGTERM as i32 || sig_i32 == Signal::SIGINT as i32 {
            // graceful shutdown。`--until` match と同じ経路
            // (= killpg(SIGTERM) → finalize escalation → SessionExitNotify → socket
            // unlink) に乗せる。handler 未登録だと daemon 即死 → child SIGHUP 巻き添え
            // 死 + socket 残骸になっていた。
            let reason = if sig_i32 == Signal::SIGINT as i32 {
                "sigint"
            } else {
                "sigterm"
            };
            state.record_registry.push_lifecycle(
                super::record::LifecycleEvent::SessionTerminatedByCondition {
                    reason: reason.to_string(),
                    ts_unix_ms: now_unix_ms(),
                },
            );
            let _ = kill_pgrp(child, Signal::SIGTERM);
            return Some(RelayOutcome::ClientDetachedOrKilled);
        }
        // SIGTSTP は意図的に無視する (= 軸 2 廃止、DR-0015 §2.3)。
        //
        // daemon は SIGTSTP を self-pipe handler 経由で受け、本 loop は何もしない。
        // この結果、外部 `kill -TSTP <daemon-pid>` を送っても daemon は STOPPED に
        // **入らない** (= signal が self-pipe へ吸い込まれて消える、実機確認済み:
        // docs/findings/2026-06-11-signal-suspend-interaction-audit.md の仮説 2)。
        // これは「daemon を外部 TSTP で止めさせない」
        // 意図的な挙動 (= daemon は常駐 anchor であるべきで、外部からの suspend で
        // 子もろとも止まると透過性が壊れる)。
        //
        // register をやめると kernel default の STOPPED に戻ってしまうため、handler
        // 登録は維持して「受けるが何もしない」状態を保つ。daemon を本当に止めたい
        // なら `kill -STOP` (= catch 不能) を使う。
        // SIGCHLD / 他の signum もここでは処理しない (= caller 側 lifecycle 経路)。
    }
    None
}

/// 子の **新規** `Stopped` transition を観測した瞬間に呼ばれる
/// (= `lifecycle.poll_with_transition`)。
///
/// DR-0017 §柱2: ユーザ / 端末起因の stop (SIGTSTP / SIGSTOP) は **意図的な操作**
/// なので daemon は **勝手に起こさない**。`SessionChildStoppedNotify` で leader に
/// follow 判断を委ねるのみ。leader 不在 / cap 不足でも **SIGCONT は送らず**、
/// stopped のまま残す (= 外側 API `hyoui kill --signal=CONT` で起こせるため
/// 「誰も起こせない」状況は構造的に存在しない)。`state.child_stopped` を立てて
/// status/list での可観測性を担保する。
///
/// daemon は **直接 raise(SIGSTOP) も親 termios も触らない**。
///
/// 子の self-stop だけが本 path に来る (= DR-0015 §2.3 で軸 2 廃止のため daemon
/// 自身が `killpg(child, SIGSTOP)` する経路は存在しない)。
fn notify_child_stopped(
    child: Pid,
    clients: &mut [ClientHandle],
    state: &SessionState,
    sig_observed: i32,
) -> Vec<u64> {
    use crate::protocol::messages::SessionChildStoppedNotify;

    // DR-0019 Update: policy は runtime 変更可能なので SessionState から読む
    // (= `hyoui set` で変更された最新値を反映)。
    let policy = state.child_suspend_policy();

    // 子が stopped であることを記録 (= status/list の可観測性、DR-0017 §柱2)。
    // AutoResume でも一旦立てる (= 直後の SIGCONT で Continued 観測時に下りる)。
    state.set_child_stopped(true);

    // DR-0016 §3: child-stopped-observed lifecycle event (= 4 段階の 1 段階目)。
    // WUNTRACED で stop transition を初めて観測した瞬間に push する。
    let sig_name = sig_num_to_name(sig_observed);
    state
        .record_registry
        .push_lifecycle(super::record::LifecycleEvent::ChildStoppedObserved {
            sig_name: sig_name.clone(),
            sig_num: sig_observed,
            pid: child.as_raw() as u32,
            ts_unix_ms: now_unix_ms(),
        });

    // DR-0019: auto-resume policy では daemon が即座に子を起こす。
    //
    // Design rationale: ここで `SessionChildStoppedNotify` を送ら**ない**。
    // 通知すると leader client が follow して自身を SIGSTOP した直後に、daemon が
    // 子だけ SIGCONT で復帰させてしまい、client が置き去り (= 子は動くのに人間の
    // 端末は止まったまま) になる race が生じる。auto-resume の意図は「誰も follow
    // させず、子を即復帰させる」なので、stopped event の record だけ残して通知は
    // 抑止する。子の Continued は次回 poll の `record_child_continued` 経路で記録される。
    if policy == ChildSuspendPolicy::AutoResume {
        let _ = kill_pgrp(child, Signal::SIGCONT);
        return Vec::new();
    }

    // DR-0017 §柱2 拡張 (2026-07-24): 全 rw client (= Rw / RwNoLeader) に broadcast。
    // 旧実装は leader 1 client にのみ送っていたが、2 つ目以降の rw attach client
    // (= 非 leader) が child stop を検知できず画面固着する bug (実測で確定) の対策。
    // ro client は「見に来た
    // だけ」なので対象外、cap `child-state-v1` を持つ client のみ notify する。
    // rw client が 0 or 全員 cap 未対応なら SIGCONT を送らず stopped のまま残す
    // (= 外側 API `hyoui kill --signal=CONT` で起こせる、DR-0017 §柱2 の
    // auto-resume fallback 廃止方針は維持)。
    let msg = ControlMessage::SessionChildStoppedNotify(SessionChildStoppedNotify {
        pid: child.as_raw() as u32,
        signal: Some(sig_name),
    });
    let mut failed = Vec::new();
    for ch in clients.iter() {
        if matches!(ch.mode, Mode::Ro) {
            continue;
        }
        if !ch.negotiated_caps.iter().any(|c| c == "child-state-v1") {
            continue;
        }
        if !send_control(ch, msg.clone()) {
            failed.push(ch.id);
        }
    }
    failed
}

/// DR-0016 §3: signal 番号から canonical な signal 名 (= "SIGTSTP" 等) を返す。
/// nix の `Signal::try_from` で reverse lookup、未知 signal は "SIG<N>" fallback。
fn sig_num_to_name(sig: i32) -> String {
    match nix::sys::signal::Signal::try_from(sig) {
        Ok(s) => s.as_str().to_string(),
        Err(_) => format!("SIG{sig}"),
    }
}

/// DR-0016 §3 4 段階の 4 段階目 (= `child-continued-observed`)。
///
/// `WaitStatus::Continued` は signal を carry しないが、kernel が continued を
/// 報告するのは SIGCONT で起きた時だけなので、固定で SIGCONT 名 + 番号で push する。
fn record_child_continued(state: &SessionState, child: Pid) {
    // DR-0017 §柱2: 子が再開したので stopped 観測フラグを下ろす (= status/list 整合)。
    state.set_child_stopped(false);
    let sig = nix::sys::signal::Signal::SIGCONT as i32;
    state
        .record_registry
        .push_lifecycle(super::record::LifecycleEvent::ChildContinuedObserved {
            sig_name: "SIGCONT".to_string(),
            sig_num: sig,
            pid: child.as_raw() as u32,
            ts_unix_ms: now_unix_ms(),
        });
}

// `handle_child_transition` は DR-0015 §2.2 で廃止 (= callback inject 経路の入り口
// だった)。新方針では `notify_child_stopped` を caller (= serve_loop) が直接呼ぶ。
// transition::Stopped 以外 (Continued / Exited) は caller 側で処理する形に統一。

/// client socket から 1 周に `recv` する上限 (DR-0037「1 周で読むのは recv 1 回分まで」)。
const CLIENT_RECV_CHUNK: usize = 64 * 1024;

/// 1 client から、この周回で処理する frame を高々 1 つ取り出す (DR-0037 段階 1)。
///
/// - decoder に揃った frame が残っていれば、socket は読まずにそれを返す
/// - 残っていなければ、`readable` (= POLLIN / POLLHUP / POLLERR) の時だけ socket
///   (O_NONBLOCK、DR-0037 段階 4) を 1 回 read し、届いた分を decoder に足して 1 frame 取り出す
/// - frame が揃わなければ `None` (= 相手が frame の途中で止まっていても待たない)
/// - 相手の close (frame の途中かどうかを問わない)、recv の error、protocol error は
///   `Some(FrameOrError::Error)` (= 呼び出し側が当該 client を切る)
///
/// Design rationale: 1 回の recv に複数 frame が入っても、処理するのは 1 周 1 frame に
/// 留め、残りは decoder に置いて次の周回 (poll を待たずに回す) で処理する。blocking の
/// `Frame::decode_from` で 1 周 1 frame ずつ読んでいた時と同じく、frame の間で client の
/// drop (自分の detach / 他 client の `detach --target=others` / backpressure 超過) や
/// leader cascade が確定してから次の frame に進む。1 周で全部処理すると、切断が決まった
/// client の後続 frame まで処理する経路ができる。
fn receive_client_frame(
    ch: &mut ClientHandle,
    readable: bool,
    scratch: &mut [u8],
) -> Option<FrameOrError> {
    if !ch.decoder.is_ready() {
        if !readable {
            return None;
        }
        let n = loop {
            match std::io::Read::read(&mut &ch.stream, scratch) {
                Ok(n) => break n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return None,
                Err(_) => return Some(FrameOrError::Error),
            }
        };
        if n == 0 {
            return Some(FrameOrError::Error);
        }
        ch.decoder.push(&scratch[..n]);
    }
    match ch.decoder.next_frame() {
        Ok(Some(frame)) => Some(FrameOrError::Frame(frame)),
        Ok(None) => None,
        Err(_) => Some(FrameOrError::Error),
    }
}

/// `current` を上限 `cap_ms` で頭打ちする。`current` が `NONE` (= 無限 block)
/// または `cap_ms` より大きいときだけ `cap_ms` に縮める。それ以外 (= 既により
/// 短い timeout) はそのまま返す。
///
/// ※ nix の `PollTimeout::as_millis` は `NONE` 時に内部 unwrap で panic するため、
///   先に `is_none()` で分岐してから ms を取り出す。
fn cap_poll_timeout(current: PollTimeout, cap_ms: u16) -> PollTimeout {
    let cap = PollTimeout::from(cap_ms);
    if current.is_none() {
        cap
    } else if let Some(ms) = current.as_millis() {
        if ms > cap_ms as u32 { cap } else { current }
    } else {
        current
    }
}

/// DR-0019 §4: daemon 側終了条件 (overall `--timeout` / idle `--idle-timeout`) の
/// 発火判定。発火するなら理由文字列 (`"timeout"` / `"idle-timeout"`)、しなければ
/// `None` を返す。
///
/// - `elapsed_since_start`: serve_loop 開始からの経過 (= overall 基準)
/// - `elapsed_since_output`: 最終 master 出力からの経過 (= idle 基準)
/// - 両方発火条件を満たす場合は overall を優先 (= 理由を一意に決める。SIGTERM 手順は
///   どちらも同じなので優先順位は表示上の問題のみ)
fn eval_timeout(
    elapsed_since_start: std::time::Duration,
    elapsed_since_output: std::time::Duration,
    timeout_ms: Option<u64>,
    idle_timeout_ms: Option<u64>,
) -> Option<&'static str> {
    if let Some(ms) = timeout_ms
        && elapsed_since_start.as_millis() >= u128::from(ms)
    {
        return Some("timeout");
    }
    if let Some(ms) = idle_timeout_ms
        && elapsed_since_output.as_millis() >= u128::from(ms)
    {
        return Some("idle-timeout");
    }
    None
}

/// DR-0019 §4: timeout / idle-timeout が有効なとき、最も近い deadline までの残り
/// ミリ秒を返す (= `poll(2)` timeout の cap に使い、deadline で確実に wake させる)。
///
/// 両方有効なら近い方 (= 小さい残り)。既に超過していたら `Some(0)` (= 即 wake)。
/// 両方無効なら `None` (= cap しない)。
fn timeout_poll_cap_ms(
    elapsed_since_start: std::time::Duration,
    elapsed_since_output: std::time::Duration,
    timeout_ms: Option<u64>,
    idle_timeout_ms: Option<u64>,
) -> Option<u64> {
    let overall_rem = timeout_ms.map(|ms| {
        let elapsed = u64::try_from(elapsed_since_start.as_millis()).unwrap_or(u64::MAX);
        ms.saturating_sub(elapsed)
    });
    let idle_rem = idle_timeout_ms.map(|ms| {
        let elapsed = u64::try_from(elapsed_since_output.as_millis()).unwrap_or(u64::MAX);
        ms.saturating_sub(elapsed)
    });
    match (overall_rem, idle_rem) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// 子 exit 検出後に遅れて届く client frame を処理し続ける drain 窓の長さ
/// (= serve_loop の `deferred_exit` doc 参照)。
const EXIT_DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_millis(100);

/// 子 exit を観測した検出点が呼ぶ共通入口。即 return せず `deferred_exit` に
/// 保留して drain 窓を開く。既に保留済なら最初の観測を保つ (= 後続の検出点は
/// reap 済の子に対する waitpid なので code を持たない)。
fn defer_child_exit(
    deferred_exit: &mut Option<RelayOutcome>,
    exit_drain_deadline: &mut Option<Instant>,
    code: Option<i32>,
) {
    if deferred_exit.is_none() {
        *deferred_exit = Some(RelayOutcome::ChildExited(code));
        *exit_drain_deadline = Some(Instant::now() + EXIT_DRAIN_BUDGET);
    }
}

/// 子の state transition を `waitpid` で 1 つ取り出し、全観測点で共通の処理に流す
/// (= exit は drain 窓へ保留、stop は `notify_child_stopped`、continue は記録)。
#[allow(clippy::too_many_arguments)]
fn observe_child_transition(
    lifecycle: &mut ChildLifecycle,
    child: Pid,
    clients: &mut [ClientHandle],
    state: &SessionState,
    deferred_exit: &mut Option<RelayOutcome>,
    exit_drain_deadline: &mut Option<Instant>,
    overflow_ids: &mut Vec<u64>,
) {
    let (child_state, transition) = lifecycle.poll_with_transition(child);
    if let ChildState::Exited(code) = child_state {
        defer_child_exit(deferred_exit, exit_drain_deadline, code);
    }
    match transition {
        Some(ChildTransition::Stopped { sig }) => {
            overflow_ids.extend(notify_child_stopped(child, clients, state, sig));
        }
        Some(ChildTransition::Continued) => record_child_continued(state, child),
        _ => {}
    }
}

/// serve loop の本体。`Session::serve` から切り出して所有権整理を平坦化。
#[allow(clippy::too_many_arguments)]
fn serve_loop(
    pty: &Pty,
    child: Pid,
    listener: &UnixSock,
    clients: &mut Vec<ClientHandle>,
    closing: &mut Vec<ClosingClient>,
    next_client_id: &mut u64,
    config: &DaemonConfig,
    state: &mut SessionState,
    scrollback: &mut Scrollback,
    screen_state: &mut ScreenState,
    pending_redraws: &mut Vec<u64>,
    sigchld_pipe: Option<&SelfPipe>,
    debug_dump: Option<&mut std::fs::File>,
) -> RelayOutcome {
    // debug_dump は loop 内で再借用するため局所変数に move する。
    let mut debug_dump = debug_dump;
    // 別 thread で進行中の handshake worker 群。worker が `do_handshake_stage`
    // を完了すると `rx` に Ok/Err が流れる。本 vector は serve_loop が所有し、各
    // iteration で try_recv で完了したものを引き取って `clients` に integrate する。
    let mut pending_handshakes: Vec<PendingHandshake> = Vec::new();
    // DR-0037 段階 1: client socket の recv 先 (全 client で共有、周回ごとに再利用)。
    let mut client_recv_buf = vec![0u8; CLIENT_RECV_CHUNK];
    // 子の Stopped/Continued 追跡。loop 越しに状態を保持する。
    let mut lifecycle = ChildLifecycle::default();
    // `run --until PATTERN` の sliding window matcher。chunk 境界を
    // 跨ぐ needle を捉えるため、直近 (needle.len() - 1) bytes を carry に残す。
    let mut until_watcher: Option<UntilWatcher> = config
        .until
        .as_ref()
        .filter(|s| !s.is_empty())
        .map(|s| UntilWatcher::new(s.clone()));
    // DR-0019 §4: 終了条件 (overall `--timeout` / idle `--idle-timeout`) の基準時刻。
    // overall は serve_loop 開始から、idle は最終 master 出力から計測する。起動後
    // 一度も出力が無いケースでも idle が発火するよう、`last_output` の初期値は
    // `serve_start` と同じにする。
    let serve_start = Instant::now();
    let mut last_output = serve_start;
    // DR-0025 Phase 1b 後半 (translate 併走): serve_loop の各 IO event を DaemonMsg に
    // 写して super-reducer を実走させる。現段階では全 domain reducer が stub のため
    // effect は出ず (= 各挿入点の debug_assert で担保)、既存 handler が従来通り挙動を
    // 担う (= 挙動不変)。lock の実 state は SessionState (`state.lock`、Phase 1a) 側に
    // あり、`daemon_state.lock` は未使用の空 stub のまま置く (= 二重管理して食い違わせ
    // ない、Phase 2 で SessionState.lock を DaemonState へ移設する)。
    let mut daemon_state = DaemonState::default();
    // 子 exit を検出しても即 return せず、**遅れて到着する client frame を
    // 短時間だけ処理し続けてから** serve_loop を抜けるための保留枠と締切。
    //
    // Design rationale: 子 exit の検出 (= step 2 の master EOF / EIO) は client
    // frame の処理 (= step 3) より前にあり、しかも client は handshake worker 経由で
    // **poll_fds 構築後に登録される**。即 return すると、(a) 同一周回で既に POLLIN
    // していた frame、(b) 登録が exit 検出に間に合わなかった client の frame、が
    // どちらも処理されずに捨てられる。短命な子では tail.request(follow=true) が
    // この窓に落ちて subscription が張られず、cleanup 段の
    // broadcast_tail_end_to_followers が対象 0 件になる。client は
    // TailEnd(ChildExited) を受け取れないまま socket close だけを観測する
    // (= `UnexpectedEof("size header")`、ubuntu CI で頻発していた flaky の実体)。
    //
    // 子は既に死んでいるので新規出力は増えない。残りは「既に飛んできた / 飛びかけて
    // いる client 要求を捌く」だけであり、短い固定 budget で drain してから抜ければ
    // 取りこぼしが無くなる。budget 経過後は従来どおり cleanup へ進む。
    //
    // 子 exit の検出点は master EOF / EIO だけでなく SIGCHLD self-pipe /
    // EINTR / Timeout (= self-pipe 無し fallback) の waitpid もあり、**全検出点が
    // この保留枠を通る** (= [`defer_child_exit`])。Linux では子 exit 時に slave
    // close (= master POLLHUP) と SIGCHLD が同一 poll 周回で ready になることがあり、
    // step 0 の SIGCHLD 経路が step 2 の master 経路より先に exit を観測する
    // (= 実測 2026-10-03、docs/findings/2026-10-03-linux-container-test-divergence.md)。
    // SIGCHLD 経路だけ即 return していると、その周回で登録された client の
    // tail.request が捨てられる。
    let mut deferred_exit: Option<RelayOutcome> = None;
    let mut exit_drain_deadline: Option<Instant> = None;
    // master を EOF / EIO まで読み切ったか。SIGCHLD 経路で exit を先に観測した場合、
    // master にはまだ子の最後の出力が残っていることがあるため、drain 窓でも
    // 読み切るまでは master を poll し続ける (= 子 exit 検出と master 読み切りは
    // 別事象)。
    let mut master_drained = false;
    // 子の state 変化は SIGCHLD self-pipe で起きて拾うが、self-pipe の SIGCHLD handler は
    // `Session::serve` 冒頭で install され、子はそれより前 (= `Session::start`) に spawn
    // 済み。間に子が止まる / 死ぬと、その SIGCHLD は default disposition で捨てられ、
    // poll を起こすものが無いまま transition が kernel の wait queue に残る (= 起動直後に
    // self-stop した子が auto-resume でも起こされず止まり続け、status も running のまま)。
    // upgrade の self-exec を跨いだ再開も同じ窓を持つ。handler install 後に 1 回だけ
    // waitpid して取りこぼしを回収する。install 後の transition は SIGCHLD でも届くが、
    // ここで先に消費しても後段の poll が StillAlive を返すだけで二重処理にはならない。
    // 取り出した stop の通知で切れた client は最初の周回の overflow 処理に回す。
    let mut startup_overflow: Vec<u64> = Vec::new();
    // upgrade.request 受理後、送信 queue (upgrade.ack を含む) を書き終えるのを待つ期限
    // (DR-0028 §4、DR-0037 段階 4)。受理した周回の次の周回冒頭で決める。
    let mut upgrade_flush_deadline: Option<Instant> = None;
    observe_child_transition(
        &mut lifecycle,
        child,
        clients,
        state,
        &mut deferred_exit,
        &mut exit_drain_deadline,
        &mut startup_overflow,
    );
    loop {
        // DR-0037 段階 4: 前の周回までに積んだ frame を書く (nonblocking、1 client あたり
        // `WRITE_BUDGET_PER_PASS` まで)。書き残しは下の poll で POLLOUT を待つ。周回の冒頭に
        // 置くのは、周回の途中の `continue` 経路でも書き込みを飛ばさないため。
        flush_clients(clients);

        // DR-0028 §2 (Phase 3): upgrade の要求 (upgrade.request の受理、または SIGUSR1) の後は
        // drain (= 同期 raw_data 経路の既完了性) を trivially 満たす。残るのは client に積んだ
        // frame (upgrade.ack を含む) を書き終えることで、exec は process ごと置き換え、client の
        // socket は CLOEXEC で閉じるので、書く前に exec すると frame が届かない (client は
        // 「recv error before ack」で失敗する)。attach 中の client と切断が決まった client
        // (closing、detach.ack 等を積んでいる) の送信 queue が全部空になる (または書き込みに
        // 失敗する) か、`UPGRADE_FLUSH_BUDGET` の期限で UpgradeRequested を返す (DR-0028 §4)。
        // closing の各自の期限ではこの間 close しない (upgrade の期限で打ち切る)。
        //
        // Design rationale: この待ちの間は client への書き込みだけを行い、子の回収 (SIGCHLD /
        // waitpid)・master の読み取り・accept・client frame の処理はしない。子の exit を
        // ここで回収すると新プロセスが exit code を得られなくなり、master の出力と listen
        // backlog の接続は新プロセスがそのまま引き継いで処理する。期限は最大 1 秒で、
        // upgrade という session の終わり際の 1 回だけ。
        if state.is_upgrade_pending() {
            write_closing(closing);
            let deadline = *upgrade_flush_deadline
                .get_or_insert_with(|| Instant::now() + UPGRADE_FLUSH_BUDGET);
            let settled = clients.iter().all(ClientHandle::send_settled) && closing.is_empty();
            if settled || Instant::now() >= deadline {
                return RelayOutcome::UpgradeRequested;
            }
            poll_writable(
                clients
                    .iter()
                    .filter(|c| !c.send_settled())
                    .map(|c| c.stream.as_fd())
                    .chain(closing.iter().map(ClosingClient::fd)),
                deadline,
            );
            continue;
        }
        // 切断が決まった client を進め、書き終えた・失敗した・期限を過ぎたものを close する。
        advance_closing(closing, Instant::now());

        // 子 exit 検出後は drain budget を使い切った時点で serve_loop を抜ける
        // (= `deferred_exit` の doc 参照)。budget 内は poll に戻り、遅れて届く
        // client frame を通常経路で処理し続ける。
        //
        // 判定を **ループ冒頭** に置くのが要点: serve_loop の途中には
        // Interrupted / Timeout 等の `continue` 経路が複数あり、末尾で判定すると
        // それらの周回で締切チェックを飛ばして永久ループになる (= 実測、
        // master を poll から外した後は Timeout 経路だけが回り続ける)。
        if exit_drain_deadline.is_some_and(|d| Instant::now() >= d)
            && let Some(o) = deferred_exit.take()
        {
            return o;
        }

        // DR-0019 §4: 終了条件の発火判定 (= ループ冒頭で毎回チェック)。発火したら
        // `--until` match と同じ手順 (= killpg(SIGTERM) → finalize escalation) に乗せ、
        // 発火理由を lifecycle event に残す。
        if config.timeout_ms.is_some() || config.idle_timeout_ms.is_some() {
            let now = Instant::now();
            if let Some(reason) = eval_timeout(
                now.duration_since(serve_start),
                now.duration_since(last_output),
                config.timeout_ms,
                config.idle_timeout_ms,
            ) {
                state.record_registry.push_lifecycle(
                    super::record::LifecycleEvent::SessionTerminatedByCondition {
                        reason: reason.to_string(),
                        ts_unix_ms: now_unix_ms(),
                    },
                );
                let _ = kill_pgrp(child, Signal::SIGTERM);
                return RelayOutcome::ClientDetachedOrKilled;
            }
        }

        // poll fd 構築: listener + master + 各 client reader (+ SIGCHLD self-pipe)
        let listener_fd = listener.as_fd();
        let master_fd = pty.master_fd();
        let mut poll_fds: Vec<PollFd> = Vec::with_capacity(
            2 + clients.len() + usize::from(sigchld_pipe.is_some()) + closing.len(),
        );
        poll_fds.push(PollFd::new(listener_fd, PollFlags::POLLIN));
        // master を EOF / EIO まで読み切ったら poll 対象から **外す**。子は既に
        // 死んでおり新規出力は無い一方、master は POLLHUP が立ちっぱなしで
        // (= POLLHUP は要求 mask に関係なく報告される) poll が即 return し続け、
        // 100ms の drain budget を busy-spin で焼いてしまうため。読み切る前
        // (= SIGCHLD 経路で exit を先に観測した直後) は子の最後の出力が残って
        // いるので poll し続ける。
        let poll_master = !master_drained;
        if poll_master {
            poll_fds.push(PollFd::new(master_fd, PollFlags::POLLIN));
        }
        // client slot の開始 index (= master を外した周回では 1 つ手前にずれる)。
        let client_base = poll_fds.len();
        // 送信 queue に書き残しがある client は POLLOUT も待つ (DR-0037 段階 4)。
        for ch in clients.iter() {
            let events = if ch.send_settled() {
                PollFlags::POLLIN
            } else {
                PollFlags::POLLIN | PollFlags::POLLOUT
            };
            poll_fds.push(PollFd::new(ch.stream.as_fd(), events));
        }
        // SIGCHLD self-pipe slot is appended last so it does not shift
        // client indexing. Tracked separately by the `sigchld_idx` offset.
        let sigchld_idx = if let Some(sp) = sigchld_pipe {
            let idx = poll_fds.len();
            poll_fds.push(PollFd::new(sp.read.as_fd(), PollFlags::POLLIN));
            Some(idx)
        } else {
            None
        };
        // 切断が決まった client は書き込みだけを待つ (受信は処理しない)。revents は見ず、
        // 次の周回冒頭の `advance_closing` で書く。
        for c in closing.iter() {
            poll_fds.push(PollFd::new(c.fd(), PollFlags::POLLOUT));
        }

        // backpressure overflow / writer dead で disconnect が必要な client_id を集める
        let mut overflow_ids: Vec<u64> = std::mem::take(&mut startup_overflow);

        // poll timeout の決定。デフォルトは無限 block (= 別 fd の POLLIN /
        // self-pipe wake で起きる) で、以下の cap を順に適用して頭打ちする:
        //
        // - pending handshake がある間は 50ms。完了通知 (mpsc) は fd-poll
        //   できないため、短い周期で try_recv する必要がある。
        // - SIGCHLD self-pipe を使えない時の fallback: ownership を取れず
        //   `sigchld_pipe == None` で動く serve は、poll_fds に self-pipe fd を
        //   積めない。pending_handshakes が空のとき poll が無限 block すると、
        //   idle 中 (= master 出力も client 入力も無い) の子 STOP / exit を
        //   一切検出できず、子が死んでも daemon が永久に起きない correctness
        //   regression になる。legacy polling 経路 (ChildLifecycle, ~500ms 粒度)
        //   に合わせて poll timeout を 500ms で頭打ちし、Timeout 経路の
        //   `lifecycle.poll_with_transition` で子の state 変化を拾えるようにする。
        let mut poll_timeout = PollTimeout::NONE;
        if !pending_handshakes.is_empty() {
            const HANDSHAKE_POLL_CAP_MS: u16 = 50;
            poll_timeout = cap_poll_timeout(poll_timeout, HANDSHAKE_POLL_CAP_MS);
        }
        if sigchld_pipe.is_none() {
            const NO_SELFPIPE_POLL_CAP_MS: u16 = 500;
            poll_timeout = cap_poll_timeout(poll_timeout, NO_SELFPIPE_POLL_CAP_MS);
        }
        // 子が stopped の間は self-pipe があっても poll を cap する。
        //
        // Design rationale: macOS (BSD) の kernel は子の **stop では SIGCHLD を
        // 送るが、continue では送らない** (実測 2026-07-29: sigaction(SIGCHLD)
        // 登録下で SIGSTOP 時に handler 1 回、SIGCONT 時に 0 回)。self-pipe wake
        // だけに頼ると復帰を検出する契機が永久に来ず、`child_stopped` latch が
        // 下りないまま `hyoui status` の `child-state` が stopped に貼り付く。
        // stopped の間だけ短周期で wake して復帰確認を回す。
        if lifecycle.is_stopped() {
            const STOPPED_CHILD_POLL_CAP_MS: u16 = 200;
            poll_timeout = cap_poll_timeout(poll_timeout, STOPPED_CHILD_POLL_CAP_MS);
        }
        // 子 exit 後の drain 窓 (= `deferred_exit`) 中は、残り budget で poll を
        // cap して締切ちょうどで wake する (= master EOF は既に消費済で二度と
        // ready にならないため、cap しないと budget 経過に気づけず block する)。
        if let Some(deadline) = exit_drain_deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            let cap = u16::try_from(rem.as_millis()).unwrap_or(u16::MAX);
            poll_timeout = cap_poll_timeout(poll_timeout, cap);
        }
        // DR-0019 §4: overall / idle timeout が有効なら、deadline までの残りで
        // poll を cap し、deadline 到達時に確実に wake してループ冒頭の eval_timeout
        // で発火させる。u16 上限 (= 約 65s) を超える残りは 65s ごとに wake して
        // 再評価する (= 最終的に必ず発火、過剰精度は不要)。
        if config.timeout_ms.is_some() || config.idle_timeout_ms.is_some() {
            let now = Instant::now();
            if let Some(rem) = timeout_poll_cap_ms(
                now.duration_since(serve_start),
                now.duration_since(last_output),
                config.timeout_ms,
                config.idle_timeout_ms,
            ) {
                let cap = u16::try_from(rem).unwrap_or(u16::MAX);
                poll_timeout = cap_poll_timeout(poll_timeout, cap);
            }
        }
        // DR-0037 段階 4: 切断が決まった client の close 期限で起きる。
        if let Some(deadline) = closing_deadline(closing) {
            // 切り上げる (= 期限の直前に 0ms で起きて空回りしない)。
            let rem = deadline.saturating_duration_since(Instant::now());
            let cap = u16::try_from(rem.as_micros().div_ceil(1000)).unwrap_or(u16::MAX);
            poll_timeout = cap_poll_timeout(poll_timeout, cap);
        }
        // DR-0037 段階 1: 受信済みで揃った frame を decoder に残している client が
        // 居る周回は poll で待たない。残りの frame は socket から既に読み出していて
        // POLLIN では起きないため、待つと次の外部イベントまで処理されない。
        let buffered_frames = clients.iter().any(|c| c.decoder.is_ready());
        if buffered_frames {
            poll_timeout = cap_poll_timeout(poll_timeout, 0);
        }
        // Timeout 経路では poll_fds の revents は使わないので、まず borrows を
        // 解いてから check_wait_timeouts / process_pending_handshakes を呼ぶ。
        // Ready 経路では revents を集めてから drop する (= 通常処理に進む)。
        let outcome_kind = poll(&mut poll_fds, poll_timeout);
        let (listener_revents, master_revents, client_revents, sigchld_ready) = match outcome_kind {
            Ok(PollOutcome::Ready(_)) => {
                let lrev = poll_fds[0].revents().unwrap_or(PollFlags::empty());
                // master を積まなかった周回 (= drain 窓) は revents 無しとして扱う。
                let mrev = if poll_master {
                    poll_fds[1].revents().unwrap_or(PollFlags::empty())
                } else {
                    PollFlags::empty()
                };
                // client id で持つ: 下の process_pending_handshakes が `--detach-others`
                // で clients を減らすことがあり、poll 時点の index は読み込み時点の
                // index と一致しない。
                let crev: Vec<(u64, PollFlags)> = clients
                    .iter()
                    .enumerate()
                    .map(|(i, ch)| {
                        let rev = poll_fds[client_base + i]
                            .revents()
                            .unwrap_or(PollFlags::empty());
                        (ch.id, rev)
                    })
                    .collect();
                let sig_ready = sigchld_idx
                    .map(|i| {
                        poll_fds[i]
                            .revents()
                            .unwrap_or(PollFlags::empty())
                            .contains(PollFlags::POLLIN)
                    })
                    .unwrap_or(false);
                drop(poll_fds);
                (lrev, mrev, crev, sig_ready)
            }
            Ok(PollOutcome::Interrupted) => {
                drop(poll_fds);
                // DR-0001 軸 1/2: SIGCHLD / SIGTSTP / SIGCONT may have
                // arrived. Drain self-pipe + dispatch policy. EINTR alone
                // (without self-pipe ready) still benefits from the same drain
                // (= no-op if empty).
                if let Some(sp) = sigchld_pipe {
                    let drained = sp.drain().unwrap_or_default();
                    if let Some(outcome) =
                        handle_suspend_signals(&drained, child, config, &lifecycle, state)
                    {
                        return outcome;
                    }
                    // SIGUSR1 の upgrade: 子の回収をせずに upgrade 待ちへ進む (冒頭の分岐)。
                    if state.is_upgrade_pending() {
                        continue;
                    }
                }
                observe_child_transition(
                    &mut lifecycle,
                    child,
                    clients,
                    state,
                    &mut deferred_exit,
                    &mut exit_drain_deadline,
                    &mut overflow_ids,
                );
                continue;
            }
            Ok(PollOutcome::Timeout) => {
                drop(poll_fds);
                // self-pipe を使えない時の fallback: self-pipe を持たない serve では poll が
                // child state transition で起きないため、timeout 起床のたびに
                // legacy polling 経路で子の STOP / CONT / exit を拾う。
                // self-pipe を持つ通常 path はここで lifecycle を触らない
                // (= Interrupted / sigchld_ready 経路で処理済、二重 poll を避ける)。
                // 例外は子が stopped の間で、macOS は continue で SIGCHLD を
                // 送らないため self-pipe 経路では復帰を拾えない (= 上の
                // poll timeout cap と対の措置)。
                if sigchld_pipe.is_none() || lifecycle.is_stopped() {
                    observe_child_transition(
                        &mut lifecycle,
                        child,
                        clients,
                        state,
                        &mut deferred_exit,
                        &mut exit_drain_deadline,
                        &mut overflow_ids,
                    );
                    // `waitpid` が continued を報告しない環境 (= macOS の self-stop
                    // した子) 向けの補完。kernel の process state を直読みして
                    // 「実は走っている」ことを確認できたら latch を下ろす。
                    if lifecycle.is_stopped()
                        && crate::sys::procstate::is_stopped(child.as_raw()) == Some(false)
                    {
                        lifecycle.clear_stopped();
                        record_child_continued(state, child);
                    }
                }
                // DR-0037 段階 1: fd に準備が無くても decoder に揃った frame がある。上の
                // 子の状態確認だけ済ませ、revents 無しの周回として通常処理に進む (= 下の
                // handshake 取り込み・「3. 各 client reader」・drop 処理は共通経路で行う)。
                if buffered_frames {
                    (PollFlags::empty(), PollFlags::empty(), Vec::new(), false)
                } else {
                    process_pending_handshakes(
                        &mut pending_handshakes,
                        config,
                        next_client_id,
                        clients,
                        state,
                        &mut daemon_state,
                        &mut overflow_ids,
                        screen_state,
                        pending_redraws,
                        closing,
                    );
                    // DR-0013 §6 Phase A: sync 終了で pending redraw を flush。
                    flush_pending_redraws_if_sync_over(clients, screen_state, pending_redraws);
                    // 後段の drop 処理 (overflow / dead) を共通化するため
                    let mut indices_to_drop: Vec<usize> = Vec::new();
                    for id in overflow_ids.drain(..) {
                        if let Some(i) = clients.iter().position(|c| c.id == id) {
                            indices_to_drop.push(i);
                        }
                    }
                    indices_to_drop.sort_unstable();
                    indices_to_drop.dedup();
                    for idx in indices_to_drop.into_iter().rev() {
                        let ch = clients.remove(idx);
                        // DR-0016 §3: client-detached lifecycle event。
                        state.record_registry.push_lifecycle(
                            super::record::LifecycleEvent::ClientDetached {
                                client_id: ch.id,
                                ts_unix_ms: now_unix_ms(),
                            },
                        );
                        // 送信 queue の残り (backpressure error 等) を書き終えてから close
                        // する (DR-0037 段階 4)。
                        retire_client(closing, ch);
                    }
                    continue;
                }
            }
            Err(e) => {
                drop(poll_fds);
                return RelayOutcome::Error(e);
            }
        };

        // 完了済 pending handshake を取り込む (= 子 client として登録、
        // または timeout で破棄)。new client 登録による leader 昇格 + mode.change
        // broadcast 等も `process_pending_handshakes` 内で処理する。
        process_pending_handshakes(
            &mut pending_handshakes,
            config,
            next_client_id,
            clients,
            state,
            &mut daemon_state,
            &mut overflow_ids,
            screen_state,
            pending_redraws,
            closing,
        );
        // DR-0013 §6 Phase A: sync 終了で pending redraw を flush。
        flush_pending_redraws_if_sync_over(clients, screen_state, pending_redraws);

        // DR-0001 軸 1/2: SIGCHLD / SIGTSTP / SIGCONT wake-up handling.
        // Drain the self-pipe + dispatch each signal byte. SIGTSTP / SIGCONT が
        // 入っていれば軸 2 / invariant 回復 policy をここで発火させる。
        // SIGCHLD については従来通り lifecycle.poll で transition を取り出し、
        // 軸 1 policy (= Stopped transition 観測時の Follow/AutoResume) を発火。
        if sigchld_ready {
            // DR-0025 Phase 1b (translate 併走): SIGCHLD self-pipe 発火を写す。waitpid
            // 経由の state 遷移解釈は Phase 3 の Child reducer が担う。
            reducer::handle_and_execute(
                &mut daemon_state,
                translate::sigchld_received(child),
                clients,
                &mut overflow_ids,
            );
            if let Some(sp) = sigchld_pipe {
                let drained = sp.drain().unwrap_or_default();
                if let Some(outcome) =
                    handle_suspend_signals(&drained, child, config, &lifecycle, state)
                {
                    return outcome;
                }
                // SIGUSR1 の upgrade: 子の回収と、この周回の残りの処理をせずに upgrade 待ちへ
                // 進む (冒頭の分岐)。
                if state.is_upgrade_pending() {
                    continue;
                }
            }
            // 子 exit は即 return しない: 同一周回の listener / master / client frame
            // (= 直前の process_pending_handshakes で登録された client の
            // tail.request を含む) を後段で処理させる。
            observe_child_transition(
                &mut lifecycle,
                child,
                clients,
                state,
                &mut deferred_exit,
                &mut exit_drain_deadline,
                &mut overflow_ids,
            );
        }

        // 1. listener: 新規 client accept (= handshake worker を spawn するだけ。
        //    handshake 自体は別 thread で動くので serve_loop は blocking しない)
        if listener_revents.contains(PollFlags::POLLIN) {
            // 集合 DoS 対策で attach 数を上限化。超過なら fd だけ accept して
            // 即 close (= 接続試行を OS に到達させない形にすると、kernel の listen
            // backlog で stuck する。一旦 fd を取って socket を close するのが安全)。
            //
            // pending handshake と attached client は **独立 cap** で
            // 頭打ちする。旧実装は両者を合算して MAX_PENDING_HANDSHAKES (= 64) で
            // 切っていたため、64 client が居る状態では新規 attach が一切できなく
            // なる事故が起きていた。現在は:
            //   - clients (= 確立済) >= MAX_CLIENTS_PER_DAEMON (64) なら reject
            //   - pending (= handshake 中) >= MAX_PENDING_HANDSHAKES (16) なら reject
            // のいずれか満たした時のみ accept を拒否する (AND ではなく OR)。
            if clients.len() >= MAX_CLIENTS_PER_DAEMON
                || pending_handshakes.len() >= MAX_PENDING_HANDSHAKES
            {
                if let Ok(fd) = listener.accept() {
                    drop(fd);
                }
                continue;
            }
            match spawn_handshake_worker(listener, config) {
                Ok(pending) => pending_handshakes.push(pending),
                Err(_) => {
                    // accept 失敗 (= EBADF / ENFILE 等): loop 継続
                }
            }
        }

        // 2. master: 子 PTY 出力を全 client に broadcast
        // master を読み切った後は master_revents は空 (= poll 対象から外している)
        // なので、ここは自然に false になる。
        let pty_ready = master_revents.contains(PollFlags::POLLIN)
            || master_revents.contains(PollFlags::POLLHUP)
            || master_revents.contains(PollFlags::POLLERR);
        if pty_ready {
            let mut buf = [0u8; 8192];
            match pty.master_fd().read_some(&mut buf) {
                // 子 exit を SIGCHLD 等で観測済 (= reap 済) の後の EOF は、master を
                // 読み切った印でしかない。waitpid は ECHILD で Alive を返すため、
                // 下の分岐に入れると ALIVE_RETRY の retry に落ちる。
                Ok(0) if deferred_exit.is_some() => master_drained = true,
                Ok(0) => {
                    let (child_state, transition) = lifecycle.poll_with_transition(child);
                    match transition {
                        Some(ChildTransition::Stopped { sig }) => {
                            let overflow = notify_child_stopped(child, clients, state, sig);
                            overflow_ids.extend(overflow);
                        }
                        Some(ChildTransition::Continued) => record_child_continued(state, child),
                        _ => {}
                    }
                    match child_state {
                        ChildState::Exited(code) => {
                            // DR-0025 Phase 1b (translate 併走): 子 exit を Reaped に写す。
                            // PTY master EOF は子終了の canonical な検出点。他 exit 検出
                            // 経路 (sigchld / EIO / EINTR / timeout) の集約は Phase 3 の
                            // Child reducer 化で waitpid transition を child::reduce へ
                            // 寄せる際に行う。
                            reducer::handle_and_execute(
                                &mut daemon_state,
                                translate::child_reaped(code),
                                clients,
                                &mut overflow_ids,
                            );
                            // 即 return せず保留し、drain 窓を開く (= 遅れて届く
                            // client frame も処理する)。`deferred_exit` の doc 参照。
                            master_drained = true;
                            defer_child_exit(&mut deferred_exit, &mut exit_drain_deadline, code);
                        }
                        ChildState::Stopped => {
                            // SIGTSTP'd 子で master EOF/POLLHUP が連続する間の
                            // busy-wait 回避。SIGCONT が来るまで 500ms 単位で待機。
                            std::thread::sleep(STOPPED_POLL_INTERVAL);
                        }
                        ChildState::Alive => {
                            std::thread::sleep(ALIVE_RETRY_INTERVAL);
                        }
                    }
                }
                Ok(n) => {
                    // DR-0025 Phase 1b (translate 併走): 子 PTY 生 bytes を Layer 1 event
                    // に写して super-reducer を実走 (stub なので effect 空)。screen_state /
                    // scrollback / broadcast の既存処理は下でそのまま続ける (= 挙動不変)。
                    reducer::handle_and_execute(
                        &mut daemon_state,
                        translate::tty_master_read(&buf[..n]),
                        clients,
                        &mut overflow_ids,
                    );
                    // `--debug-dump` の raw bytes 書き出し。
                    // 子 PTY からの bytes は scrollback / vt100 へ渡る **前** の生
                    // chunk なので、ここで append すれば「daemon が観測した最初の
                    // 形」が保存される (= state 経由の翻訳なし、ANSI escape も含む)。
                    if let Some(f) = debug_dump.as_mut() {
                        use std::io::Write as _;
                        if let Err(e) = f.write_all(&buf[..n]) {
                            crate::daemon_log!(
                                "hyoui: --debug-dump write 失敗: {e} (以後 dump 中止)"
                            );
                            debug_dump = None;
                        }
                    }
                    // DR-0016 §8: out event hook — 子 PTY 生 bytes を screen 加工 /
                    // broadcast の **直前** で record sink に push する (= 加工前の
                    // 「daemon が観測した最初の形」を録画する、debug_dump と同じ意図)。
                    state.record_registry.push_bytes_out(&buf[..n]);
                    // scrollback に push してから broadcast (subscription 種類で encoding 分岐)
                    let now = Instant::now();
                    // DR-0019 §4: idle-timeout は master 出力の最終時刻基準。新 bytes
                    // 受信のたびに基準を更新する (= 子が喋り続ける限り idle は発火しない)。
                    last_output = now;
                    scrollback.push(now, buf[..n].to_vec());
                    // DR-0013 §3: bytes は本 wrapper を経由してから broadcast へ。
                    // sync_in_progress / cell / cursor / mode 等の state を更新する。
                    // Phase A では既存 broadcast / wait / tail との **併存**で、
                    // 生 bytes も従来通り流す (= breaking 回避、§10)。
                    // Phase B で生 byte broadcast を state-driven に置換する。
                    screen_state.process(&buf[..n]);
                    overflow_ids.extend(broadcast_master_bytes(clients, &buf[..n], now));
                    // `--until PATTERN` match 検査。一致した瞬間に
                    // 子 process group へ SIGTERM を投げて session 終了させる。
                    // (broadcast / scrollback の後で match 判定するのは、最後の
                    // chunk も client / scrollback には届けるため。)
                    // 子 exit を観測済 (= SIGCHLD 経路で reap 済、master の残りを読み
                    // 切っている最中) なら kill する相手が居ない。終了理由は子自身の
                    // exit なので、保留中の ChildExited(code) を優先して match 判定しない。
                    if deferred_exit.is_none()
                        && let Some(ref mut w) = until_watcher
                        && w.feed(&buf[..n])
                    {
                        // DR-0019 §4: until match も timeout / idle-timeout と同じ
                        // 「daemon 側終了条件」なので lifecycle event を残す (= record.rs
                        // の SessionTerminatedByCondition doc が謳う reason "until")。
                        state.record_registry.push_lifecycle(
                            super::record::LifecycleEvent::SessionTerminatedByCondition {
                                reason: "until".to_string(),
                                ts_unix_ms: now_unix_ms(),
                            },
                        );
                        let _ = kill_pgrp(child, Signal::SIGTERM);
                        // finalize_child が SIGTERM → wait → SIGKILL を実施。
                        // `ClientDetachedOrKilled` を返すことで finalize 経路に
                        // 乗せる (= `kill` subcommand と同じ後始末)。
                        return RelayOutcome::ClientDetachedOrKilled;
                    }
                }
                // EOF と同じ (= Linux の master は slave 全 close 後に EIO を返す)。
                Err(Error::Errno(nix::errno::Errno::EIO)) if deferred_exit.is_some() => {
                    master_drained = true;
                }
                Err(Error::Errno(nix::errno::Errno::EIO)) => {
                    let (child_state, transition) = lifecycle.poll_with_transition(child);
                    match transition {
                        Some(ChildTransition::Stopped { sig }) => {
                            let overflow = notify_child_stopped(child, clients, state, sig);
                            overflow_ids.extend(overflow);
                        }
                        Some(ChildTransition::Continued) => record_child_continued(state, child),
                        _ => {}
                    }
                    match child_state {
                        // EOF と同じく保留する (= EIO も master 側の子終了検出点)。
                        ChildState::Exited(code) => {
                            master_drained = true;
                            defer_child_exit(&mut deferred_exit, &mut exit_drain_deadline, code);
                        }
                        ChildState::Stopped => {
                            std::thread::sleep(STOPPED_POLL_INTERVAL);
                        }
                        ChildState::Alive => {
                            std::thread::sleep(ALIVE_RETRY_INTERVAL);
                        }
                    }
                }
                Err(Error::Errno(nix::errno::Errno::EAGAIN)) => {}
                Err(e) => return RelayOutcome::Error(e),
            }
        }

        // 3. 各 client reader: decode frame → 処理
        // frame ハンドリングは state / 他 client への副作用 (= lock state 変化、
        // broadcast 等) を持つため、まず frame を取り出してから処理する。
        let mut frames_to_process: Vec<(usize, FrameOrError)> = Vec::new();
        // poll 後に登録された client (= revents 無し) と、revents 無しで decoder に揃った
        // frame を残している client も含め、現在の clients 全員を見る。
        //
        // poll から読み込みまでの間に clients は「途中の要素が抜ける (`--detach-others`)」
        // 「末尾に足される (handshake 完了)」しか起きないので、現在の clients は poll 時点の
        // 並び (= `client_revents`) の部分列 + 末尾の新規になる。poll 時点の並びを前から 1 回
        // だけ走査し、抜けた client の分は読み飛ばして id を突き合わせる。末尾の新規 client
        // は対応が無く (走査は末尾まで進むだけ) readable=false になる。
        let mut revents_iter = client_revents.iter().peekable();
        for idx in 0..clients.len() {
            let ch = &mut clients[idx];
            let mut readable = false;
            while let Some(&&(id, revents)) = revents_iter.peek() {
                revents_iter.next();
                if id == ch.id {
                    readable = revents.contains(PollFlags::POLLIN)
                        || revents.contains(PollFlags::POLLHUP)
                        || revents.contains(PollFlags::POLLERR);
                    break;
                }
            }
            match receive_client_frame(ch, readable, &mut client_recv_buf) {
                None => {}
                Some(FrameOrError::Frame(frame)) => {
                    // DR-0025 Phase 1b (translate 併走): frame 受信を写す (client id のみ、
                    // frame 実体は運ばない placeholder 主義)。kind 別の認可 / 処理は下の
                    // handle_client_frame が従来通り担う (= 挙動不変)。
                    let client_id = ch.id;
                    reducer::handle_and_execute(
                        &mut daemon_state,
                        translate::client_frame_received(client_id),
                        clients,
                        &mut overflow_ids,
                    );
                    frames_to_process.push((idx, FrameOrError::Frame(frame)));
                }
                Some(FrameOrError::Error) => frames_to_process.push((idx, FrameOrError::Error)),
            }
        }

        let mut indices_to_drop: Vec<usize> = Vec::new();
        // backpressure overflow / writer dead で集まった client_id → indices に変換
        for id in overflow_ids.drain(..) {
            if let Some(i) = clients.iter().position(|c| c.id == id) {
                indices_to_drop.push(i);
            }
        }
        let mut should_return: Option<RelayOutcome> = None;
        for (idx, fre) in frames_to_process {
            if should_return.is_some() {
                break;
            }
            match fre {
                FrameOrError::Frame(frame) => {
                    match handle_client_frame(
                        pty,
                        child,
                        idx,
                        frame,
                        clients,
                        state,
                        &mut daemon_state,
                        scrollback,
                        screen_state,
                        config,
                    ) {
                        ClientFrameOutcome::Continue => {}
                        ClientFrameOutcome::DropClient => indices_to_drop.push(idx),
                        // DR-0020 §4: detach --target=others/all で複数 client を drop。
                        // 後段の dedup / 逆順 remove / leader cascade に乗る。
                        ClientFrameOutcome::DropClients {
                            indices,
                            cancel_pending,
                        } => {
                            indices_to_drop.extend(indices);
                            // others/all は in-flight handshake
                            // (= pending) もキャンセルする。entry drop で worker 側
                            // socket が close され、成立しかけの接続は handshake 失敗
                            // として終わる (= detach をすり抜ける race を防ぐ)。
                            if cancel_pending {
                                pending_handshakes.clear();
                            }
                        }
                        ClientFrameOutcome::TerminateSession(o) => should_return = Some(o),
                    }
                }
                FrameOrError::Error => {
                    // protocol error / EOF → 当該 client を切る
                    indices_to_drop.push(idx);
                }
            }
        }

        // drop 対象を逆順で remove (= leader cascade + lock auto-release 含む)
        // 重複 index も発生しうるので dedup する
        indices_to_drop.sort_unstable();
        indices_to_drop.dedup();
        let mut dropped_any_leader = false;
        // DR-0025 Phase 2-α2: detach 由来の effect (= holder 切断時の
        // ClientBroadcast(ModeChange)) はループ内で蓄積し、LeaderNotify の後に
        // execute する (= 既存の broadcast 順序「drop 群 → LeaderNotify →
        // ModeChange」の保存)。
        let mut detach_effects: Vec<reducer::Effect> = Vec::new();
        for idx in indices_to_drop.into_iter().rev() {
            let ch = clients.remove(idx);
            let detached_id = ch.id;
            if ch.leader {
                dropped_any_leader = true;
            }
            // DR-0025 Phase 2-α2: client detach は「Client reducer → Lock への
            // ClientDisconnected dispatch → (holder なら) ClientBroadcast(ModeChange)
            // Effect」の reducer 経路が lock auto-release を担う。leader cascade の
            // reducer 化は Phase 2-γ (ClientRegistry pure 化) で行い、現段階では下の
            // 既存処理 (elevate_next_leader) が担う。
            detach_effects.extend(reducer::handle(
                &mut daemon_state,
                translate::client_detached(detached_id),
            ));
            // 送信 queue の残り (失敗 ack・detach ack・backpressure error 等) を書き終えて
            // から close する (DR-0037 段階 4、closing)。queue が空ならここで close。
            // 相手が読まなくても serve_loop は待たない (close 期限は poll の timeout)。
            retire_client(closing, ch);
            // DR-0016 §3: client-detached lifecycle event。lock auto-release が
            // 起きた場合は lock-released は別途 push しない (= explicit な
            // LockRelease 経路でないため、observer は client-detached + lock_holder
            // 変化で推定する想定。GC の Released event から lock-released lifecycle を
            // 発火するのは record の Effect 化 (DR-0025 Phase 2-γ) で扱う)。
            state
                .record_registry
                .push_lifecycle(super::record::LifecycleEvent::ClientDetached {
                    client_id: detached_id,
                    ts_unix_ms: now_unix_ms(),
                });
        }

        // leader cascade: leader が消えた場合、次の Rw client を昇格させる
        if dropped_any_leader {
            let new_leader = elevate_next_leader(clients);
            broadcast_control(
                clients,
                &ControlMessage::LeaderNotify(LeaderNotify {
                    client_id: new_leader,
                }),
            );
        }

        // lock 自動解放: lock holder が抜けた場合の ModeChange(Rw) broadcast は
        // 蓄積した detach effect の execute が担う (= 実行位置は旧手書き broadcast と
        // 同一 = LeaderNotify の後)。非 holder の detach では effect が無く no-op。
        reducer::execute_with_feedback(
            &mut daemon_state,
            detach_effects,
            clients,
            &mut overflow_ids,
        );

        if let Some(o) = should_return {
            return o;
        }
    }
}

/// serve_loop の relay 結果。
#[derive(Debug)]
pub(super) enum RelayOutcome {
    /// 子 PTY 側で EOF を検出 (= 子 process が exit した)。exit code が判明していれば
    /// `Some(code)` に保持する (= waitpid を 2 度呼ばないため)。
    ChildExited(Option<i32>),
    /// client が `detach` / `kill` を送ったか socket EOF。`kill` の場合は子に
    /// signal が送られた状態でこの enum に至る。
    ClientDetachedOrKilled,
    /// 回復不能な error (= protocol violation 等)。
    Error(Error),
    /// DR-0028: self-exec upgrade を要求された (upgrade.request の受理、または隠し SIGUSR1)。
    /// serve_loop は client に積んだ frame を書き終えてから (期限 `UPGRADE_FLUSH_BUDGET`) 返す。
    /// `Session::serve` は本 outcome を受けたら `finalize_child` や socket unlink
    /// を **迂回** し、`daemon::upgrade::perform_self_exec` に fd 所有権を渡す
    /// (= 子 PID / 子 との親子関係 / listener bind をそのまま新プロセスへ引き継ぐ)。
    UpgradeRequested,
}

/// 子 PTY exit を見届けて SIGTERM → SIGKILL に昇格するまでの grace 期間。
///
/// `finalize_child` の `ClientDetachedOrKilled` 経路 (= legacy `Kill { wait: true }`
/// client / `--until` match) で、SIGTERM を ignore する子のために daemon が
/// **無限 blocking waitpid で孤児化する**のを防ぐ上限。2026-06-11 の孤児 daemon
/// 騒ぎの根源がこの無限 wait だった。
///
/// 値の根拠: `Session::drop` (= panic 経路) は 500ms → SIGKILL だが、正常 terminate
/// 経路は子の後始末 (state flush 等) にもう少し余裕を持たせる。5s は対話 app の
/// graceful shutdown に十分で、daemon が「見届け中」に占有される時間としても許容範囲。
const FINALIZE_TERM_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// SIGKILL に昇格してから子の終了を見届けるまでの期限 (DR-0037 K-5)。
///
/// 値の根拠: SIGKILL は catch / ignore できず、通常は数 ms で reap できる。大きな address
/// space の後始末で数百 ms かかることがあるので余裕を見て 2s。これを超えるのは D state 等で
/// kernel が子を終わらせられない時で、待ち続けても戻らない。[`FINALIZE_TERM_GRACE`] と
/// 合わせても `hyoui kill --wait` の既定 timeout (10s) に収まる。
const FINALIZE_KILL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

/// SIGKILL を送っても [`FINALIZE_KILL_DEADLINE`] までに reap できなかった子を置いて daemon が
/// 終わる時の exit code (DR-0037 Q4)。`session.exit.notify` の `exit_status` として client
/// (`hyoui run` / `attach` の exit code) に届く。
///
/// Design rationale: 125 は、子の exit code の慣習 (signal 死の `128 + signum`、shell の
/// 126 = 実行できない / 127 = 見つからない、hyoui の子が exec / chdir の失敗で使う 127) とも、
/// hyoui 自身の exit code (1 / 2 / 3 / 4 / 9) とも重ならない。GNU coreutils の `env` /
/// `timeout` / `nice` 等や `docker run` が「ラッパー自身の失敗で、コマンドの終了状態を報告
/// できない」に使う値で、「子の終了を見届けられなかった」と意味が近い。子が自分で 125 で
/// 終わった場合とは exit code だけでは区別できない (exit code が u8 である以上、どの値も
/// 子の exit code の空間と重なる)。
const EXIT_CHILD_UNREAPED: i32 = 125;

/// 子 PTY を reap して exit code を返す。**必ず有限時間で返る** (= 孤児 daemon 防止)。
///
/// outcome に応じて:
/// - `ChildExited(Some(code))`: 既に `child_actually_exited` で reap 済、code をそのまま返す
/// - `ChildExited(None)`: exit 検知だが code 未取得 → waitpid で確認
/// - `ClientDetachedOrKilled`: 子はまだ生きている可能性 → SIGCONT+SIGTERM →
///   [`FINALIZE_TERM_GRACE`] まで `waitpid(WNOHANG)` polling → 超過したら SIGKILL
///   昇格 → [`FINALIZE_KILL_DEADLINE`] まで同じく polling → 超過したら reap せずに
///   [`EXIT_CHILD_UNREAPED`] を返す ([`reap_after_kill`])
///
/// SIGCONT 併送は shell の job control 慣行 (= stopped な子に TERM を送っても
/// pending のまま配送されないため、起こしてから効かせる)。
///
/// signal で終了の場合は shell convention に従い `128 + signum` を返す。
fn finalize_child(child: Pid, outcome: &RelayOutcome) -> Result<i32, Error> {
    // `child_actually_exited` で既に code を取得済なら、それを優先 (waitpid を
    // 二重に呼ぶと ECHILD になる)。
    if let RelayOutcome::ChildExited(Some(code)) = outcome {
        return Ok(*code);
    }

    // ChildExited (= 子は既に死んでいる、reap だけ) は blocking reap で即返る。
    if matches!(outcome, RelayOutcome::ChildExited(_)) {
        return reap_blocking(child);
    }

    // client 都合の終了 (= legacy wait:true kill / --until)。子に SIGCONT+SIGTERM を
    // 送ってから grace 付きで wait。既に exit 済なら kill は ESRCH で失敗 → 無視。
    // process group 全体に向けて、子が exec した孫 (= shell の background
    // job 等) も同じ SIGTERM で reap 対象にする。
    let _ = kill_pgrp(child, Signal::SIGCONT);
    let _ = kill_pgrp(child, Signal::SIGTERM);

    let try_reap = move || waitpid(child, Some(WaitPidFlag::WNOHANG));
    if let Some(code) = reap_until(Instant::now() + FINALIZE_TERM_GRACE, try_reap)? {
        return Ok(code);
    }
    // grace 超過 = 子が SIGTERM を ignore。SIGKILL に昇格して見届ける。
    let _ = kill_pgrp(child, Signal::SIGKILL);
    reap_after_kill(child, Instant::now() + FINALIZE_KILL_DEADLINE, try_reap)
}

/// `deadline` まで `try_reap` (= `waitpid(WNOHANG)`) を呼び続けて子の終了を見届ける。
/// 見届けたら exit code (signal 死は `128 + signum`) を、`deadline` を過ぎたら `None` を返す。
/// loop の外 (serve_loop を抜けた後の終了処理) で使う polling で、loop 内の state 化は
/// DR-0037 段階 6。
fn reap_until(
    deadline: Instant,
    mut try_reap: impl FnMut() -> nix::Result<WaitStatus>,
) -> Result<Option<i32>, Error> {
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);
    loop {
        match try_reap() {
            Ok(WaitStatus::Exited(_, code)) => return Ok(Some(code)),
            Ok(WaitStatus::Signaled(_, sig, _)) => return Ok(Some(128 + (sig as i32))),
            // StillAlive / stopped / continued の中間状態は deadline 判定して継続 polling。
            Ok(_) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            // 既に reap 済 (= SIGCHLD ハンドラが拾った等)。SIGTERM kill の慣行 code。
            Err(nix::errno::Errno::ECHILD) => return Ok(Some(143)),
            Err(e) => return Err(Error::from(e)),
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// SIGKILL 昇格後の見届け (DR-0037 K-5)。`deadline` を過ぎても reap できない子 (D state 等)
/// は回収せずに [`EXIT_CHILD_UNREAPED`] を返す。daemon はそのまま終了し、子は init / launchd
/// に引き取られて回収される (blocking の `waitpid` で待つと、戻らない子に daemon が道連れに
/// なる)。
fn reap_after_kill(
    child: Pid,
    deadline: Instant,
    try_reap: impl FnMut() -> nix::Result<WaitStatus>,
) -> Result<i32, Error> {
    if let Some(code) = reap_until(deadline, try_reap)? {
        return Ok(code);
    }
    crate::daemon_log!(
        "hyoui: SIGKILL を送った子 (pid {child}) を期限内に回収できなかった \
         (uninterruptible sleep 等)。回収せずに終了する (exit code {EXIT_CHILD_UNREAPED})"
    );
    Ok(EXIT_CHILD_UNREAPED)
}

/// 子を blocking で reap し切る。`finalize_child` の ChildExited 経路で使う。
fn reap_blocking(child: Pid) -> Result<i32, Error> {
    loop {
        match waitpid(child, Some(WaitPidFlag::empty())) {
            Ok(WaitStatus::Exited(_, code)) => return Ok(code),
            Ok(WaitStatus::Signaled(_, sig, _)) => return Ok(128 + (sig as i32)),
            Ok(_) => continue,
            Err(nix::errno::Errno::EINTR) => continue,
            // 既に reap 済 (= SIGCHLD ハンドラが拾った等)。子は自分で終わっている。
            Err(nix::errno::Errno::ECHILD) => return Ok(0),
            Err(e) => return Err(Error::from(e)),
        }
    }
}

// Drop impl の責務分担 (Session 自体も `Option<SessionInner>` を持つ Drop を実装する):
// - listener (UnixSock) は自身の Drop で socket file を unlink
// - pty (Pty) は自身の Drop で master fd を close
// - 正常 path (Session::serve) では `self.inner.take()` で `SessionInner` を
//   move-out し、destructure で pty/child/listener を取り出す。serve の末尾で
//   self が drop されるとき `Session::drop` は `inner == None` で no-op。
//   子の reap は `finalize_child` が担当する
// - `serve` を呼ばずに Session が drop された場合 (test panic / early
//   return) は `impl Drop for Session` (= session.rs 上部) が `inner == Some`
//   を見て SIGTERM → 500ms wait → SIGKILL で子を reap して orphan を防ぐ

#[cfg(test)]
mod tests {
    use super::super::accept::constant_time_eq;
    use super::super::control::signal_name_to_nix_signal;
    use super::super::lock::{generate_lock_token, should_assign_leader};
    use super::*;
    use crate::protocol::messages::{
        Detach, DetachTarget, ErrorCode, Kill, LockResult, SessionMode, TailEndReason,
    };
    use crate::protocol::{
        Frame, HandshakeRequest, HandshakeResponse, MVP_CAPS, TYPE_CBOR_CONTROL, TYPE_RAW_DATA,
    };
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    use tempfile::TempDir;

    /// DR-0037 K-5 / Q4: SIGKILL 後も期限まで reap できない子 (D state 等) は、回収せずに
    /// `EXIT_CHILD_UNREAPED` を返す。D state は再現できないので、`waitpid(WNOHANG)` の代わりに
    /// 常に「まだ生きている」を返す注入点で期限超過を作る。
    #[test]
    fn reap_after_kill_gives_up_with_its_own_exit_code_past_the_deadline() {
        let mut calls = 0;
        let code = reap_after_kill(
            Pid::this(),
            Instant::now() + Duration::from_millis(50),
            || {
                calls += 1;
                Ok(WaitStatus::StillAlive)
            },
        )
        .expect("reap_after_kill");
        assert_eq!(code, EXIT_CHILD_UNREAPED);
        assert_ne!(code, 128 + Signal::SIGKILL as i32);
        assert!(calls > 1, "期限まで確認を繰り返すはず: calls={calls}");
    }

    /// 期限内に reap できれば、SIGKILL で終わった子の exit code (`128 + 9`) をそのまま返す。
    #[test]
    fn reap_after_kill_reports_the_kill_when_reaped_in_time() {
        let mut polls = 0;
        let code = reap_after_kill(
            Pid::this(),
            Instant::now() + Duration::from_secs(10),
            || {
                polls += 1;
                Ok(if polls < 3 {
                    WaitStatus::StillAlive
                } else {
                    WaitStatus::Signaled(Pid::this(), Signal::SIGKILL, false)
                })
            },
        )
        .expect("reap_after_kill");
        assert_eq!(code, 128 + Signal::SIGKILL as i32);
    }

    /// 実際の子でも、SIGKILL 後の見届けは期限内に reap して `128 + 9` を返す (= 注入点を
    /// 外した `waitpid(WNOHANG)` の経路)。
    #[test]
    fn reap_after_kill_reaps_a_real_killed_child() {
        let spawned = crate::sys::pty::Pty::spawn(&["sleep", "30"], 80, 24, None).expect("spawn");
        let child = spawned.child;
        nix::sys::signal::kill(child, Signal::SIGKILL).expect("SIGKILL");
        let code = reap_after_kill(child, Instant::now() + FINALIZE_KILL_DEADLINE, move || {
            waitpid(child, Some(WaitPidFlag::WNOHANG))
        })
        .expect("reap_after_kill");
        assert_eq!(code, 128 + Signal::SIGKILL as i32);
    }

    /// `kill_pgrp` は「child が process group leader でない」場合に
    /// **pgrp 送信をしない** (= 自プロセスグループを巻き添えにしない)。
    ///
    /// 回帰対象 (2026-07-26 Linux で直接観測): `setpgid(0, 0)` が失敗した child は
    /// daemon 自身と同じ pgid のままで、旧実装の `kill(-child_pid)` が
    /// **test プロセス自身と兄弟 daemon を SIGTERM** していた。無関係な test が
    /// `UnexpectedEof("size header")` で落ちる原因。
    ///
    /// 検証方法: 自分自身を対象にする (= child の pgrp == 自分の pgrp という、
    /// まさに自爆する条件)。SIGCONT は既に動作中のプロセスには実質無害なので、
    /// 単体送信に落ちていれば test は生き残る。旧実装なら pgrp 送信になっていた。
    #[test]
    fn kill_pgrp_falls_back_to_single_target_when_child_shares_our_group() {
        let me = nix::unistd::getpid();
        // 前提の明示: 自分自身は当然「自分と同じ pgrp」に居る。
        assert_eq!(
            nix::unistd::getpgid(Some(me)).expect("getpgid"),
            nix::unistd::getpgrp(),
            "この test は「対象が自分と同じ process group に居る」状況を前提にする"
        );
        // 新実装は同一 pgrp を検出して単体送信に落ちる (= 自爆しない)。
        assert!(
            kill_pgrp(me, Signal::SIGCONT).is_ok(),
            "自分と同じ pgrp の対象には単体送信で届くべき"
        );
    }

    fn make_temp_socket_dir() -> TempDir {
        let dir = tempfile::Builder::new()
            .prefix("hyoui-test-")
            .tempdir()
            .expect("tempdir");
        // parent dir を mode 0700 にする (UnixSock::listen の前提)
        use std::os::unix::fs::PermissionsExt;
        let perm = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(dir.path(), perm).expect("chmod 0700");
        dir
    }

    fn long_running_cmd() -> Vec<String> {
        // 30 秒 sleep。test 中に確実に alive。
        vec!["/bin/sleep".into(), "30".into()]
    }

    /// SIGSTOP を送った子が止まりきるまで待ち、止まらずに終わっていたら落とす。
    ///
    /// 停止の完了は子が CPU を得て signal を処理した時点で、送ってからの時間は負荷で
    /// 大きく変わる。待つ回数・時間で合否を決めず、kernel の停止報告を待つ。`WNOWAIT`
    /// なので報告は消費せず、後続の `waitpid(WUNTRACED)` / `ChildLifecycle::poll` が
    /// そのまま観測できる。
    fn assert_child_stopped(pid: Pid) {
        let code = crate::sys::procstate::wait_stopped_nowait(pid.as_raw())
            .expect("waitid(WSTOPPED|WEXITED|WNOWAIT)");
        assert_eq!(
            code,
            libc::CLD_STOPPED,
            "子は止まらずに終わった (si_code = {code}、CLD_EXITED = {}、CLD_KILLED = {})",
            libc::CLD_EXITED,
            libc::CLD_KILLED
        );
    }

    fn cleanup_child(pid: Pid) {
        // 子 process が orphan で残らないように SIGKILL → wait。
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
        let _ = nix::sys::wait::waitpid(pid, None);
    }

    // ---- DR-0019 §4: timeout / idle-timeout 判定 helper unit tests ----

    #[test]
    fn eval_timeout_none_when_disabled() {
        // 両方 None なら発火しない (= default)。
        assert_eq!(
            eval_timeout(
                Duration::from_secs(999),
                Duration::from_secs(999),
                None,
                None
            ),
            None
        );
    }

    #[test]
    fn eval_timeout_overall_fires_at_threshold() {
        // overall: start からの経過が timeout_ms 以上で "timeout"。
        assert_eq!(
            eval_timeout(
                Duration::from_millis(1000),
                Duration::from_millis(0),
                Some(1000),
                None
            ),
            Some("timeout")
        );
        // 未達なら None。
        assert_eq!(
            eval_timeout(
                Duration::from_millis(999),
                Duration::from_millis(0),
                Some(1000),
                None
            ),
            None
        );
    }

    #[test]
    fn eval_timeout_idle_fires_on_output_gap() {
        // idle: 最終出力からの経過が idle_timeout_ms 以上で "idle-timeout"。
        assert_eq!(
            eval_timeout(
                Duration::from_secs(100),
                Duration::from_millis(500),
                None,
                Some(500)
            ),
            Some("idle-timeout")
        );
        assert_eq!(
            eval_timeout(
                Duration::from_secs(100),
                Duration::from_millis(499),
                None,
                Some(500)
            ),
            None
        );
    }

    #[test]
    fn eval_timeout_overall_takes_priority_over_idle() {
        // 両方発火条件を満たす場合は overall ("timeout") を優先する
        // (= 発火理由を一意に決める。どちらでも SIGTERM 手順は同じ)。
        assert_eq!(
            eval_timeout(
                Duration::from_millis(2000),
                Duration::from_millis(2000),
                Some(1000),
                Some(1000)
            ),
            Some("timeout")
        );
    }

    #[test]
    fn timeout_poll_cap_ms_returns_remaining_until_nearest_deadline() {
        // overall のみ: 残り = timeout - elapsed_start。
        assert_eq!(
            timeout_poll_cap_ms(
                Duration::from_millis(300),
                Duration::from_millis(0),
                Some(1000),
                None
            ),
            Some(700)
        );
        // idle のみ: 残り = idle - elapsed_output。
        assert_eq!(
            timeout_poll_cap_ms(
                Duration::from_millis(0),
                Duration::from_millis(200),
                None,
                Some(500)
            ),
            Some(300)
        );
        // 両方: より近い deadline を採る (= 小さい方)。
        assert_eq!(
            timeout_poll_cap_ms(
                Duration::from_millis(300),
                Duration::from_millis(200),
                Some(1000),
                Some(500)
            ),
            Some(300) // idle 残り 300 < overall 残り 700
        );
        // 無効なら None (= cap しない)。
        assert_eq!(
            timeout_poll_cap_ms(
                Duration::from_millis(0),
                Duration::from_millis(0),
                None,
                None
            ),
            None
        );
        // 既に超過していたら 0 (= 即 wake)。
        assert_eq!(
            timeout_poll_cap_ms(
                Duration::from_millis(2000),
                Duration::from_millis(0),
                Some(1000),
                None
            ),
            Some(0)
        );
    }

    // ---- cap_poll_timeout unit tests ----

    /// NONE (= 無限 block) は常に cap で頭打ちされる。
    /// SIGCHLD self-pipe を使えない時の fallback (self-pipe 不在 + pending_handshakes 空) で poll が
    /// 無限 block して idle 子の stop/exit を見逃す regression を塞ぐ要。
    #[test]
    fn cap_poll_timeout_caps_none_to_cap() {
        let capped = cap_poll_timeout(PollTimeout::NONE, 500);
        assert_eq!(capped.as_millis(), Some(500));
    }

    /// cap より大きい既存 timeout は cap に縮む。
    #[test]
    fn cap_poll_timeout_shrinks_larger_value() {
        let capped = cap_poll_timeout(PollTimeout::from(2000u16), 500);
        assert_eq!(capped.as_millis(), Some(500));
    }

    /// cap より小さい既存 timeout はそのまま (= より短い cap が既に効いている)。
    #[test]
    fn cap_poll_timeout_keeps_smaller_value() {
        let capped = cap_poll_timeout(PollTimeout::from(50u16), 500);
        assert_eq!(capped.as_millis(), Some(50));
    }

    /// cap と同値はそのまま (= 余計に再生成しない)。
    #[test]
    fn cap_poll_timeout_keeps_equal_value() {
        let capped = cap_poll_timeout(PollTimeout::from(500u16), 500);
        assert_eq!(capped.as_millis(), Some(500));
    }

    // ---- UntilWatcher unit tests ----

    /// chunk 内に needle が完全に含まれる場合は即 match。
    #[test]
    fn until_watcher_matches_within_single_chunk() {
        let mut w = UntilWatcher::new("STOPHERE".into());
        assert!(w.feed(b"some output STOPHERE more"));
    }

    /// needle が chunk 境界を跨ぐ場合も carry 経由で正しく match。
    #[test]
    fn until_watcher_matches_across_chunk_boundary() {
        let mut w = UntilWatcher::new("STOPHERE".into());
        // 1 chunk 目: needle の前半 (= partial match) のみ
        assert!(!w.feed(b"prefix STOP"));
        // 2 chunk 目: needle の後半。carry + new で連結し match
        assert!(w.feed(b"HERE suffix"));
    }

    /// needle 不一致なら false を返し続ける + carry に末尾 (needle.len()-1)
    /// bytes だけ残る (= memory が肥大しない)。
    #[test]
    fn until_watcher_misses_keep_only_tail_in_carry() {
        let mut w = UntilWatcher::new("XYZ".into());
        assert!(!w.feed(b"abcdefghij"));
        // needle.len() - 1 = 2 bytes 残る (= "ij")
        assert_eq!(w.carry.len(), 2);
        assert_eq!(w.carry, b"ij");
        assert!(!w.feed(b"klmnop"));
        // carry が肥大しないこと: 高々 needle.len() - 1
        assert_eq!(w.carry.len(), 2);
    }

    /// empty needle は無効 (= 何が入っても false)。`DaemonConfig` 側で空 string
    /// は filter されているが、defense-in-depth で watcher 単体でも false を返す。
    #[test]
    fn until_watcher_empty_needle_never_matches() {
        let mut w = UntilWatcher::new(String::new());
        assert!(!w.feed(b"anything"));
    }

    /// DR-0017 §柱2 (層 2): `notify_child_stopped` は leader 不在時に **SIGCONT を
    /// 送らない** (= auto-resume fallback 廃止)。子は stopped のまま残り、
    /// `state.child_stopped()` が立つ (= status/list で可観測)。
    ///
    /// 旧実装は leader 不在で無条件 `killpg(child, SIGCONT)` していたため、
    /// `kill -STOP` した子が即起こされて止まらなかった (= ^Z bug 層 2)。
    ///
    /// PTY child を使うため `#[ignore]` (= ローカルで `--ignored` 実行)。
    #[ignore = "PTY child を使う、ローカルで --ignored 実行 (DR-0017 §柱2 層 2 検証)"]
    #[test]
    fn notify_child_stopped_does_not_auto_resume_without_leader() {
        use crate::sys::Pty;
        use nix::sys::signal::Signal;
        use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};

        let spawned = Pty::spawn(&["cat"], 80, 24, None).expect("spawn cat");
        crate::sys::pty::wait_cat_running(spawned.pty.master_fd());
        let child = spawned.child;

        // 子を SIGSTOP で停止させる (= ^Z 相当の停止状態を作る)。
        nix::sys::signal::kill(child, Signal::SIGSTOP).expect("SIGSTOP");
        assert_child_stopped(child);
        // WUNTRACED で stop transition を回収 (= notify_child_stopped が呼ばれる前提)。
        let reported = waitpid(child, Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED));
        assert!(
            matches!(reported, Ok(WaitStatus::Stopped(_, _))),
            "停止済みの子は WUNTRACED で Stopped を報告するはず: {reported:?}"
        );

        // leader 不在 (= clients 空) で notify_child_stopped を呼ぶ。
        let state = SessionState::default();
        let mut clients: Vec<ClientHandle> = Vec::new();
        // policy は SessionState default (= Notify)。
        let overflow = notify_child_stopped(child, &mut clients, &state, Signal::SIGTSTP as i32);
        assert!(overflow.is_empty(), "no leader = no notify overflow");

        // DR-0017: stopped 観測フラグが立つ (= 可観測性)。
        assert!(
            state.child_stopped(),
            "child_stopped flag must be set for status/list observability"
        );

        // 子が **依然 stopped のまま** であることを確認 (= auto-resume されていない)。
        // SIGCONT を送られていれば WCONTINUED が観測できてしまうが、ここでは
        // WNOHANG | WUNTRACED で「まだ stopped」を複数回確認する。
        let mut still_stopped = true;
        for _ in 0..10 {
            match waitpid(
                child,
                Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED | WaitPidFlag::WCONTINUED),
            ) {
                // StillAlive = 既に回収済 stop の latch、または何も新規 transition なし。
                Ok(WaitStatus::StillAlive) | Ok(WaitStatus::Stopped(_, _)) => {}
                Ok(WaitStatus::Continued(_)) => {
                    still_stopped = false;
                    break;
                }
                other => panic!("unexpected wait status: {other:?}"),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            still_stopped,
            "DR-0017: daemon must NOT auto-resume a stopped child when no leader is present"
        );

        // cleanup
        let _ = nix::sys::signal::kill(child, Signal::SIGCONT);
        let _ = nix::sys::signal::kill(child, Signal::SIGKILL);
        let _ = waitpid(child, Some(WaitPidFlag::empty()));
    }

    /// DR-0017 §柱2 拡張 (2026-07-24 修正):
    /// `notify_child_stopped` は全 rw client (= `Rw` / `RwNoLeader`) に
    /// `SessionChildStoppedNotify` を broadcast する。ro client には送らない。
    /// cap `child-state-v1` 未対応 client も対象外。
    ///
    /// 旧実装は leader 1 client だけに送っていたため、非 leader rw client が
    /// child stop を検知できず画面固着する bug があった。
    #[test]
    fn notify_child_stopped_broadcasts_to_all_rw_clients_excluding_ro() {
        use crate::protocol::Mode;
        use std::os::unix::net::UnixStream;

        // ClientHandle を 4 種類作る:
        // 0: leader rw + child-state-v1 → 受信すべし
        // 1: non-leader rw + child-state-v1 → 受信すべし (本 fix の主対象)
        // 2: ro + child-state-v1 → 受信しない (見に来ただけ)
        // 3: rw + cap 未対応 → 受信しない (protocol 上通知できない)
        let mut peers: Vec<UnixStream> = Vec::new();
        let mut clients: Vec<ClientHandle> = Vec::new();
        for (id, mode, leader, caps) in [
            (0u64, Mode::Rw, true, vec!["child-state-v1".to_string()]),
            (
                1,
                Mode::RwNoLeader,
                false,
                vec!["child-state-v1".to_string()],
            ),
            (2, Mode::Ro, false, vec!["child-state-v1".to_string()]),
            (3, Mode::Rw, false, vec![]),
        ] {
            let (peer, stream) = UnixStream::pair().expect("pair");
            clients.push(
                ClientHandle::new(id, mode, leader, caps, stream, 1 << 20).expect("client handle"),
            );
            peers.push(peer);
        }

        let state = SessionState::default();
        // policy default は Notify (= broadcast 経路)、AutoResume ではない。
        // 適当な自己 pid を child として渡す (Notify policy では kill しないので安全)。
        let self_pid = nix::unistd::Pid::from_raw(std::process::id() as i32);
        let overflow = notify_child_stopped(self_pid, &mut clients, &state, Signal::SIGTSTP as i32);
        assert!(
            overflow.is_empty(),
            "no writer 詰まりは発生しないはず: {overflow:?}"
        );

        // rw + cap 保持者だけが受信する
        assert!(
            clients[0].pop_queued_frame().is_some(),
            "leader rw + cap: 受信すべき"
        );
        assert!(
            clients[1].pop_queued_frame().is_some(),
            "non-leader rw + cap: 受信すべき (本 fix の主対象)"
        );
        assert!(
            clients[2].pop_queued_frame().is_none(),
            "ro client: 受信すべきでない (見に来ただけ)"
        );
        assert!(
            clients[3].pop_queued_frame().is_none(),
            "cap 未対応 rw client: 受信すべきでない (protocol 上通知できない)"
        );

        // state 側の可観測性フラグは維持
        assert!(state.child_stopped(), "child_stopped フラグは立てられる");
    }

    /// `ChildLifecycle` は SIGSTOP / SIGCONT の transition を取りこぼさず、
    /// stopped 中は `ChildState::Stopped` を返し続け、SIGCONT 後は `Alive` に戻る。
    /// 旧実装 (waitpid without WUNTRACED) では stop 検出が dead code で、
    /// 結果として 5ms sleep の busy-wait に陥っていた。
    #[test]
    fn child_lifecycle_tracks_stopped_continued_transitions() {
        use crate::sys::Pty;
        use nix::sys::signal::Signal;

        // cat: stdin blocking で確実に alive。
        let spawned = Pty::spawn(&["cat"], 80, 24, None).expect("spawn cat");
        crate::sys::pty::wait_cat_running(spawned.pty.master_fd());
        let child = spawned.child;

        let mut lc = ChildLifecycle::default();

        // 初期状態: Alive
        match lc.poll(child) {
            ChildState::Alive => {}
            other => panic!("expected Alive initially, got {other:?}"),
        }

        // SIGSTOP を送る → 止まりきってから poll すれば 1 回目で Stopped を観測
        nix::sys::signal::kill(child, Signal::SIGSTOP).expect("SIGSTOP");
        assert_child_stopped(child);
        let polled = lc.poll(child);
        assert!(
            matches!(polled, ChildState::Stopped),
            "should observe Stopped after SIGSTOP: {polled:?}"
        );

        // 続けて poll しても Stopped が latch されている (= state を保持)
        for _ in 0..3 {
            assert!(
                matches!(lc.poll(child), ChildState::Stopped),
                "Stopped should latch across polls"
            );
        }

        // SIGCONT で再開 → Alive に戻る
        nix::sys::signal::kill(child, Signal::SIGCONT).expect("SIGCONT");
        let mut saw_alive = false;
        for _ in 0..50 {
            if matches!(lc.poll(child), ChildState::Alive) {
                saw_alive = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_alive, "should observe Alive after SIGCONT");

        // cleanup
        let _ = nix::sys::signal::kill(child, Signal::SIGKILL);
        // exit を観測してから return (= zombie 残さない)
        let mut saw_exited = false;
        for _ in 0..100 {
            if matches!(lc.poll(child), ChildState::Exited(_)) {
                saw_exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_exited, "should reap after SIGKILL");
    }

    /// regression: stopped 中の連続 poll は CPU spin にならない。
    /// 旧実装は `waitpid(WNOHANG)` のみで stop transition を捕捉できず、
    /// `ChildState::Alive` を返して 5ms sleep の loop に陥っていた。
    /// 本テストは `ChildLifecycle::poll` が stop 中に `Stopped` を返し、
    /// caller が `STOPPED_POLL_INTERVAL` (500ms) で sleep できることを確認する。
    #[test]
    fn child_lifecycle_avoids_busywait_while_stopped() {
        use crate::sys::Pty;
        use nix::sys::signal::Signal;

        let spawned = Pty::spawn(&["cat"], 80, 24, None).expect("spawn cat");
        crate::sys::pty::wait_cat_running(spawned.pty.master_fd());
        let child = spawned.child;
        nix::sys::signal::kill(child, Signal::SIGSTOP).expect("SIGSTOP");
        assert_child_stopped(child);

        let mut lc = ChildLifecycle::default();

        // 1 秒間連続で poll 結果が Stopped を返すこと
        let start = std::time::Instant::now();
        let mut polls = 0;
        while start.elapsed() < Duration::from_millis(50) {
            match lc.poll(child) {
                ChildState::Stopped => polls += 1,
                other => panic!("unexpected state during stop: {other:?}"),
            }
        }
        assert!(polls > 0, "polled at least once during stop window");

        // cleanup
        let _ = nix::sys::signal::kill(child, Signal::SIGCONT);
        let _ = nix::sys::signal::kill(child, Signal::SIGKILL);
        let _ = waitpid(child, None);
    }

    #[test]
    fn start_spawns_child_and_binds_socket() {
        let dir = make_temp_socket_dir();
        let sock = dir.path().join("test.sock");
        let cfg = DaemonConfig::new("test", sock.clone(), long_running_cmd());
        let session = Session::start(cfg).expect("start");

        assert_eq!(session.session_id(), "test");
        assert_eq!(session.socket_path(), sock.as_path());
        assert!(session.pty().master_fd().as_raw_fd() >= 0);

        let pid = session.child_pid();
        drop(session); // Drop で listener が unlink される
        cleanup_child(pid);
        assert!(!sock.exists(), "socket should be unlinked on Drop");
    }

    /// `Session::start` 後に `serve`/`run` を呼ばずに drop されると、
    /// 子 PTY は SIGTERM → 500ms 待ち → SIGKILL の順で reap され、
    /// orphan process として残らない。
    #[test]
    fn session_drop_kills_orphan_child() {
        let dir = make_temp_socket_dir();
        let sock = dir.path().join("drop.sock");
        // SIGTERM を無視せず素直に死ぬ sleep。30s alive。
        let cmd = vec!["/bin/sleep".into(), "30".into()];
        let cfg = DaemonConfig::new("drop-test", sock.clone(), cmd);
        let session = Session::start(cfg).expect("start");
        let pid = session.child_pid();

        // 子は alive (= WNOHANG で StillAlive)
        let pre = waitpid(pid, Some(WaitPidFlag::WNOHANG)).expect("waitpid pre");
        assert!(
            matches!(pre, WaitStatus::StillAlive),
            "child should be alive, got {pre:?}"
        );

        drop(session); // Drop で SIGTERM → reap

        // Drop 後は既に reap 済 → ECHILD を期待。Linux/macOS の signal 配送
        // race を避けるため最大 1s リトライ。
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        let mut reaped = false;
        while std::time::Instant::now() < deadline {
            match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
                Err(nix::errno::Errno::ECHILD) => {
                    reaped = true;
                    break;
                }
                Ok(WaitStatus::Exited(_, _)) | Ok(WaitStatus::Signaled(_, _, _)) => {
                    reaped = true;
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(
            reaped,
            "child {pid:?} should be reaped by Session::drop, but waitpid still reports it alive"
        );

        // socket は UnixSock::drop で unlink される (= 既存挙動と同じ)
        assert!(!sock.exists(), "socket should be unlinked");
    }

    /// `Session::Drop` の kill 経路は子の process group 全体に送られ、
    /// 子が exec した shell が背後に置いた孫 (= `sh -c 'sleep ... &'`) も
    /// orphan として残さず即時 reap される。
    ///
    /// 旧実装 (= `kill(child, SIGTERM)` 単発) では、shell session leader だけが
    /// 終了し、孫 sleep は init/launchd に reparent されて生き残っていた。
    /// 本テストは killpg 化後の挙動 (= 孫 PID が ESRCH を返す = 死亡) を確認する。
    #[test]
    fn session_drop_kills_grandchild_via_killpg() {
        // 孫 PID を受け渡すための tmp ファイル。
        let pid_dir = tempfile::tempdir().expect("pid tempdir");
        let pid_file = pid_dir.path().join("grandchild.pid");

        let dir = make_temp_socket_dir();
        let sock = dir.path().join("killpg.sock");
        // sh -c で sleep を background に置き、$! を pid_file に書く。
        // sleep の stdin/stdout は /dev/null にして slave PTY を握らない
        // (= SIGHUP に依存せず、純粋に killpg だけで死ぬことを検証する)。
        //
        // 親 sh は `wait` で sleep を待つ → SIGTERM で sh 自身が死ぬ →
        // 旧実装ならここで sleep が orphan 化、新実装なら killpg で sleep も死ぬ。
        let pid_path_str = pid_file
            .to_str()
            .expect("pid_file path is utf8")
            .to_string();
        let script =
            format!("sleep 30 </dev/null >/dev/null 2>&1 & echo $! > {pid_path_str}; wait");
        let cmd = vec!["/bin/sh".into(), "-c".into(), script];
        let cfg = DaemonConfig::new("killpg-test", sock.clone(), cmd);
        let session = Session::start(cfg).expect("start");
        let shell_pid = session.child_pid();

        // 孫 PID が書き出されるまで最大 2 秒待つ。
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let grandchild_pid: i32 = loop {
            if let Ok(s) = std::fs::read_to_string(&pid_file)
                && let Some(line) = s.lines().next()
                && let Ok(pid) = line.trim().parse::<i32>()
            {
                break pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "grandchild PID file {pid_file:?} not written within 2s"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(grandchild_pid > 0, "grandchild pid must be positive");

        // 孫が live であることを確認 (= signal 0 で ESRCH でない)。
        let grandchild = Pid::from_raw(grandchild_pid);
        assert!(
            kill(grandchild, None).is_ok(),
            "grandchild {grandchild_pid} should be alive before drop"
        );

        // Session を drop → Drop impl の killpg(SIGTERM → SIGKILL) で
        // shell + 孫 sleep の両方が死ぬはず。
        drop(session);

        // 孫が消えるまで待つ。ESRCH (= プロセス無し) を期待。
        // killpg の SIGTERM → 500ms 待ち → SIGKILL の最悪ケースに余裕を加えて 3s。
        let kill_deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut grandchild_dead = false;
        while std::time::Instant::now() < kill_deadline {
            match kill(grandchild, None) {
                Err(nix::errno::Errno::ESRCH) => {
                    grandchild_dead = true;
                    break;
                }
                Ok(()) | Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert!(
            grandchild_dead,
            "grandchild {grandchild_pid} should be killed via killpg, but is still alive after 3s"
        );

        // shell も既に reap 済のはず (= Session::Drop が waitpid している)。
        // grandchild は他 process なので waitpid できない (= orphan reaper の責務)。
        // ECHILD が返れば既に reap されている。
        let _ = shell_pid; // unused warning 抑止
    }

    #[test]
    fn start_rejects_empty_cmd() {
        let dir = make_temp_socket_dir();
        let sock = dir.path().join("test.sock");
        let cfg = DaemonConfig::new("test", sock, Vec::<String>::new());
        let err = Session::start(cfg).expect_err("must error");
        assert!(matches!(err, Error::Invalid(_)));
    }

    fn client_connect_with_retry(path: &std::path::Path) -> UnixStream {
        // retry budget は 200 attempts (= 2s) に拡大 (旧 50 = 500ms)。
        // CI 高負荷下で daemon の listen 開始が遅れた場合に false-fail しないよう
        // 余裕を持たせる。成功すれば実時間はほぼ変わらない (= 早期 break)。
        let mut attempts = 0;
        let fd = loop {
            match crate::sys::socket::connect(path) {
                Ok(fd) => break fd,
                Err(_) if attempts < 200 => {
                    attempts += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("client connect failed: {e:?}"),
            }
        };
        UnixStream::from(fd)
    }

    fn do_client_handshake(stream: &mut UnixStream) -> HandshakeResponse {
        // DR-0013 §4 Phase A: handshake response 直後に daemon が
        // attach 復元用 raw_data frame を 1 つ送る。test code は control を
        // 期待するので、redraw frame を 1 個読み捨てる。
        do_client_handshake_keep_redraw(stream).0
    }

    /// `do_client_handshake` と同じ handshake を行い、attach 復元用 redraw frame の
    /// body を捨てずに返す。
    ///
    /// 子の出力を待つ test は redraw body を [`read_until_contains`] の初期値に
    /// 渡すこと。attach 前に子が出した bytes は live raw_data ではなく redraw
    /// (= screen state からの復元) にだけ載るため、redraw を捨てると marker を
    /// 永久に待つ (= 子の出力と attach の前後は子の起動速度次第で、Linux の
    /// dash では attach 前に出力し切ることが多い。
    /// docs/findings/2026-10-03-linux-container-test-divergence.md)。
    fn do_client_handshake_keep_redraw(stream: &mut UnixStream) -> (HandshakeResponse, Vec<u8>) {
        let req = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|s| s.to_string()).collect(),
            mode: Mode::Rw,
            exclusive: false,
            detach_others: false,
            token: None,
        });
        let body = req.encode_to_vec().expect("cbor encode");
        Frame::cbor_control(body)
            .encode_to(stream)
            .expect("write handshake");
        stream.flush().expect("flush");
        let resp_frame = Frame::decode_from(stream).expect("decode response");
        let resp =
            match ControlMessage::decode_from(resp_frame.body.as_slice()).expect("decode cbor") {
                ControlMessage::HandshakeResponse(r) => r,
                other => panic!("unexpected: {other:?}"),
            };
        let redraw = read_attach_redraw(stream);
        (resp, redraw)
    }

    /// DR-0013 §4 Phase A test helper:
    /// 手動 handshake する test (= `do_client_handshake` を使わない経路) でも
    /// handshake response の直後に attach 復元用 raw_data frame が 1 つ来るため、
    /// それを読み捨てるための共通ヘルパ。
    fn discard_attach_redraw(stream: &mut UnixStream) {
        let _ = read_attach_redraw(stream);
    }

    /// handshake response 直後の attach 復元用 raw_data frame を 1 つ読み、body を
    /// 返す。raw frame でなければ panic (= 順序仮定違反のサイン)。frame は常に
    /// 1 つ来る (= `build_attach_redraw` は pristine 画面 (= 子がまだ何も描画して
    /// いない) では空 bytes を返すが、空 body の frame として送られる)。
    fn read_attach_redraw(stream: &mut UnixStream) -> Vec<u8> {
        let f = Frame::decode_from(stream).expect("attach redraw frame");
        assert_eq!(
            f.ty,
            crate::protocol::TYPE_RAW_DATA,
            "expected attach redraw raw_data frame after handshake response, got ty={}",
            f.ty
        );
        f.body
    }

    // ---- Session::serve tests ----

    fn spawn_serve_thread(
        cmd: Vec<String>,
    ) -> (
        String,
        std::path::PathBuf,
        TempDir,
        std::thread::JoinHandle<Result<i32, Error>>,
    ) {
        let dir = make_temp_socket_dir();
        let session_id = "demo".to_string();
        let sock_path = dir.path().join("test.sock");
        let cfg = DaemonConfig::new(session_id.clone(), sock_path.clone(), cmd);
        let session = Session::start(cfg).expect("start");
        let handle = std::thread::spawn(move || session.serve());
        (session_id, sock_path, dir, handle)
    }

    /// `run --until PATTERN` を DaemonConfig.until で渡すと、子 PTY
    /// 出力に PATTERN が現れた瞬間 daemon が子に SIGTERM を投げて session が
    /// 終了する。bash で `STOPHERE` を出力したあと `SHOULDNOT` を出すコマンドを
    /// 走らせ、`SHOULDNOT` の前に session が終わる (= until 機能配線済) ことを
    /// 確認する。
    #[test]
    fn run_until_terminates_child_on_pattern_match() {
        let dir = make_temp_socket_dir();
        let sock_path = dir.path().join("until.sock");
        // bash -c 'echo START; sleep 0.3; echo STOPHERE; sleep 5; echo SHOULDNOT'
        // STOPHERE 直後に SIGTERM が届けば、5 秒の sleep を待たずに即終了するはず。
        let cmd = vec![
            "/bin/bash".into(),
            "-c".into(),
            "echo START; sleep 0.3; echo STOPHERE; sleep 5; echo SHOULDNOT".into(),
        ];
        let mut cfg = DaemonConfig::new("until-test", sock_path.clone(), cmd);
        cfg.until = Some("STOPHERE".into());
        let session = Session::start(cfg).expect("start");
        let handle = std::thread::spawn(move || session.serve());

        // session 終了を 3s 以内に確認する (= 5 秒 sleep の前に SIGTERM が
        // 効いていることの保証)。
        let start = std::time::Instant::now();
        let mut joined = None;
        while start.elapsed() < Duration::from_secs(3) {
            if handle.is_finished() {
                joined = Some(handle.join());
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let res = joined.expect("daemon should terminate within 3s after --until match");
        // SIGTERM で死ぬので shell convention の 128 + 15 = 143 が一般的。
        // ただし bash の trap 等で異なる場合もあるので exit code 自体は緩く確認。
        let exit = res.expect("daemon thread").expect("daemon serve result");
        assert!(
            exit != 0,
            "process killed by --until should exit non-zero, got {exit}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "session must end within 3s of STOPHERE; elapsed = {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn serve_handles_single_client_kill() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());
        let mut stream = client_connect_with_retry(&sock_path);
        let _resp = do_client_handshake(&mut stream);
        let kill_msg = ControlMessage::Kill(Kill {
            signal: None,
            wait: true,
        });
        let body = kill_msg.encode_to_vec().expect("encode kill");
        Frame::cbor_control(body)
            .encode_to(&mut stream)
            .expect("send kill");
        stream.flush().expect("flush");

        let exit = handle.join().expect("daemon thread").expect("daemon serve");
        assert_eq!(exit, 143);
    }

    #[test]
    fn serve_handles_sequential_clients() {
        // 1 client が detach → 2 つ目 client が attach → 2 つ目が kill で終了
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        // client 1: attach → detach
        {
            let mut s = client_connect_with_retry(&sock_path);
            let _r = do_client_handshake(&mut s);
            let body = ControlMessage::Detach(Detach {
                target: DetachTarget::Myself,
            })
            .encode_to_vec()
            .expect("encode");
            Frame::cbor_control(body).encode_to(&mut s).expect("send");
            s.flush().expect("flush");
            // socket close は drop で
        }
        // 短い間を空けて 2 つ目 attach
        std::thread::sleep(Duration::from_millis(50));

        // client 2: attach → kill
        {
            let mut s = client_connect_with_retry(&sock_path);
            let _r = do_client_handshake(&mut s);
            let body = ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode");
            Frame::cbor_control(body).encode_to(&mut s).expect("send");
            s.flush().expect("flush");
        }

        let exit = handle.join().expect("daemon thread").expect("daemon serve");
        // kill による終了 = 143
        assert_eq!(exit, 143);
    }

    #[test]
    fn serve_handles_two_concurrent_clients() {
        // 同時に 2 client attach → 片方が kill 送信で session 終了
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let _r1 = do_client_handshake(&mut s1);

        let mut s2 = client_connect_with_retry(&sock_path);
        let r2 = do_client_handshake(&mut s2);
        // 2 つ目 client は別 client_id を割り当てられる
        assert_ne!(r2.client_id, 0);

        // s1 が kill 送信
        let body = ControlMessage::Kill(Kill {
            signal: None,
            wait: true,
        })
        .encode_to_vec()
        .expect("encode");
        Frame::cbor_control(body).encode_to(&mut s1).expect("send");
        s1.flush().expect("flush");

        let exit = handle.join().expect("daemon thread").expect("daemon serve");
        assert_eq!(exit, 143);
    }

    #[test]
    fn serve_propagates_child_exit_code() {
        let false_path = if std::path::Path::new("/usr/bin/false").exists() {
            "/usr/bin/false"
        } else {
            "/bin/false"
        };
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(vec![false_path.into()]);

        // 子は即 exit するが、accept 前に exit すると hang する可能性。先に接続。
        let mut s = client_connect_with_retry(&sock_path);
        let _r = do_client_handshake(&mut s);

        let exit = handle.join().expect("daemon thread").expect("daemon serve");
        assert_eq!(exit, 1);
    }

    /// `Session::start` (= 子 spawn) と `serve` (= SIGCHLD handler install) の間に子が
    /// 止まっても、auto-resume が子を起こす。間で止まった子の SIGCHLD は handler が無い
    /// ので捨てられ、serve は transition を起動時の waitpid でしか拾えない。
    ///
    /// 子が止まったことを kernel の process state で確かめてから serve を始め、窓を
    /// 確実に踏ませる。self-pipe の所有権は process 内で 1 serve だけなので、並走する
    /// 他 test に取られると 500ms 周期の polling 経路で動き、本 test は窓を踏まずに通る
    /// (= nextest の process 分離下でのみ回帰を検出する)。
    #[test]
    fn serve_auto_resumes_child_stopped_before_serve() {
        let dir = make_temp_socket_dir();
        let sock_path = dir.path().join("prestop.sock");
        let cmd = vec![
            "/bin/sh".into(),
            "-c".into(),
            "kill -STOP $$; exit 7".into(),
        ];
        let mut cfg = DaemonConfig::new("prestop", sock_path, cmd);
        cfg.on_child_suspend = ChildSuspendPolicy::AutoResume;
        let session = Session::start(cfg).expect("start");
        let child = session.child_pid();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while crate::sys::procstate::is_stopped(child.as_raw()) != Some(true) {
            if std::time::Instant::now() >= deadline {
                drop(session);
                panic!("子が self-stop しなかった");
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let handle = std::thread::spawn(move || session.serve());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !handle.is_finished() {
            if std::time::Instant::now() >= deadline {
                // test から起こして子を exit させ、serve を通常経路で終わらせてから落とす
                // (= reap を serve に残す。test 側で reap すると serve が子を見失う)。
                let _ = nix::sys::signal::kill(child, nix::sys::signal::Signal::SIGCONT);
                let _ = handle.join();
                panic!("serve 開始前に止まった子が auto-resume で起こされなかった");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let exit = handle.join().expect("daemon thread").expect("daemon serve");
        assert_eq!(exit, 7, "子は起こされて `exit 7` まで進むはず");
    }

    // ---- helper unit tests ----

    /// `core_dump_allowed_value` は `Some("1")` のときだけ true。
    /// 未設定 / 空文字 / 他の値 (`"0"`, `"true"`, `"yes"`) はすべて false。
    #[test]
    fn core_dump_allowed_value_only_matches_one() {
        assert!(core_dump_allowed_value(Some("1")));
        assert!(!core_dump_allowed_value(None));
        assert!(!core_dump_allowed_value(Some("")));
        assert!(!core_dump_allowed_value(Some("0")));
        assert!(!core_dump_allowed_value(Some("true")));
        assert!(!core_dump_allowed_value(Some("yes")));
        assert!(!core_dump_allowed_value(Some("1\n")));
    }

    /// `RLIMIT_CORE` を観測・変更する test を直列にする (= 片方が soft を上げる間に、もう
    /// 片方が「start の後は soft 0」を読まない)。他の `Session::start` は soft を 0 にするだけ
    /// なので、ここに入れなくても両 test の assert を崩さない。
    static CORE_LIMIT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// `Session::start` 通過後は daemon の `RLIMIT_CORE` の soft が 0 になり
    /// (= panic / SIGSEGV で daemon の core dump が書かれない)、hard は呼び出し元の値の
    /// まま残る (= 子が継承して上げ直せなくならない、DR-0043 決定 5)。
    ///
    /// 同じ process で `Session::start` を呼ぶ他の test と並列に走っても、hyoui が hard を
    /// 変えることは無く、soft はどの start の後も 0 なので、どちらの assert も順序に依らない。
    #[test]
    fn session_start_lowers_only_the_core_soft_limit() {
        use crate::sys::raw::{caller_core_limit, getrlimit_core};

        let _guard = CORE_LIMIT_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = getrlimit_core().expect("getrlimit before");
        let dir = make_temp_socket_dir();
        let sock = dir.path().join("core.sock");
        let cfg = DaemonConfig::new("core-test", sock, long_running_cmd());
        let session = Session::start(cfg).expect("start");
        let pid = session.child_pid();
        drop(session);
        cleanup_child(pid);

        let rl = getrlimit_core().expect("getrlimit");
        assert_eq!(
            rl.soft, 0,
            "RLIMIT_CORE soft must be 0 after Session::start"
        );
        assert_eq!(
            rl.hard, before.hard,
            "RLIMIT_CORE hard must stay at the caller's value"
        );
        let saved = caller_core_limit().expect("Session::start saves the caller's limit");
        assert_eq!(saved.hard, before.hard, "saved hard = the caller's hard");
    }

    /// DR-0043 決定 5: `Session::start` が起こした子は、daemon が下げる前の呼び出し元の
    /// `RLIMIT_CORE` (soft / hard) で exec する。子の `sh` に `ulimit` を 1 行で報告させ、
    /// 保存値を `ulimit` の表記 (512 byte 単位 / `unlimited`) にしたものと比べる。
    ///
    /// 呼び出し元の soft が 0 だと、子が soft を戻したかを区別できないので、まだ誰も
    /// 保存していなければ (= この test が process で最初の `Session::start`。nextest は test
    /// ごとに process を分ける) 先に soft を 1 MiB にしておく。`cargo test` で他の test が先に
    /// 保存していた時は、その保存値で同じことを確かめる。test process の hard が 0 (= hard 0
    /// の process の下で走らせた時) だと soft も上げられず、`core=0,0` の一致を見るだけになる。
    #[test]
    fn session_child_starts_with_the_caller_core_limit() {
        use crate::sys::raw::caller_core_limit;
        use std::io::Read;

        let _guard = CORE_LIMIT_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if caller_core_limit().is_none() {
            crate::sys::raw::set_core_soft_limit_for_test(1024 * 1024).expect("raise core soft");
        }
        let dir = make_temp_socket_dir();
        let sock = dir.path().join("core-child.sock");
        // sh の `ulimit -c` は単位が実装で違う (dash は POSIX の 512 byte、macOS の
        // /bin/sh = bash は 1024 byte) ので、getrlimit の値を byte のまま出させる。
        let cmd = vec![
            "python3".to_string(),
            "-I".to_string(),
            "-c".to_string(),
            "import resource; s, h = resource.getrlimit(resource.RLIMIT_CORE); \
             print(f'core={s},{h}')"
                .to_string(),
        ];
        let session = Session::start(DaemonConfig::new("core-child", sock, cmd)).expect("start");
        let pid = session.child_pid();
        let saved = caller_core_limit().expect("Session::start saves the caller's limit");
        let master = session
            .pty()
            .master_fd()
            .try_clone_to_owned()
            .expect("dup master");
        master.set_nonblocking(false).expect("blocking master");
        let mut out = String::new();
        // sh は 1 行出して exit。master EOF (PTY なので EIO) まで読む。
        let _ = std::fs::File::from(master).read_to_string(&mut out);
        drop(session);
        cleanup_child(pid);

        // python の resource.RLIM_INFINITY は C の RLIM_INFINITY をそのまま int にした値
        // (macOS / Linux とも u64 の最大値か -1)。符号の違いを避けて byte のまま比べる。
        let to_py = |v: u64| -> String {
            if v == libc::RLIM_INFINITY {
                "inf".to_string()
            } else {
                v.to_string()
            }
        };
        let out = out
            .lines()
            .map(|l| {
                let l = l.trim_end_matches('\r');
                let Some(rest) = l.strip_prefix("core=") else {
                    return l.to_string();
                };
                let norm = |x: &str| match x.parse::<i128>() {
                    Ok(-1) => "inf".to_string(),
                    Ok(n) if n == i128::from(libc::RLIM_INFINITY) => "inf".to_string(),
                    _ => x.to_string(),
                };
                let mut it = rest.splitn(2, ',');
                let (a, b) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
                format!("core={},{}", norm(a), norm(b))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let expected = format!("core={},{}", to_py(saved.soft), to_py(saved.hard));
        assert!(
            out.lines().any(|l| l == expected),
            "child must report {expected:?}: output={out:?}"
        );
    }

    #[test]
    fn generate_lock_token_unique_and_hex32() {
        let a = generate_lock_token().expect("urandom open");
        let b = generate_lock_token().expect("urandom open");
        assert_eq!(a.len(), 32, "token must be 32 hex chars (16 bytes)");
        assert_eq!(b.len(), 32);
        assert_ne!(a, b, "two tokens must differ");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn should_assign_leader_picks_first_rw() {
        let clients: Vec<ClientHandle> = Vec::new();
        assert!(should_assign_leader(&clients, Mode::Rw));
        assert!(!should_assign_leader(&clients, Mode::Ro));
        assert!(
            !should_assign_leader(&clients, Mode::RwNoLeader),
            "rw-no-leader は明示拒否なので leader 取らない"
        );
    }

    // (session_mode の導出 test は lock state の DaemonState 移設 (DR-0025 Phase 2-α2)
    // に伴い LockState 側へ一本化: lock.rs::session_mode_reflects_holder が同じ検証意図
    // (= holder の有無で session_mode が導出される) をカバーする)

    // ---- leader / lock e2e tests (= serve_loop 経由) ----

    /// 2nd rw client は leader を取らない (1st が既に leader)。
    #[test]
    fn serve_only_first_rw_becomes_leader() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let r1 = do_client_handshake(&mut s1);
        assert!(r1.leader);

        let mut s2 = client_connect_with_retry(&sock_path);
        let r2 = do_client_handshake(&mut s2);
        assert!(!r2.leader, "2nd rw client must not be leader");
        assert_ne!(r1.client_id, r2.client_id);

        // cleanup: kill
        let body = ControlMessage::Kill(Kill {
            signal: None,
            wait: true,
        })
        .encode_to_vec()
        .expect("encode");
        Frame::cbor_control(body).encode_to(&mut s1).expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// DR-0044 の e2e。実 PTY の子 (SIGWINCH で `WINCHED` を出す bash) を相手に:
    ///
    /// - handshake.response は接続時点の寸法 (既定 80x24) を `window-size` に載せる
    ///   (leader にも ro にも)
    /// - leader の resize が適用されると、ro の client に `resize.notify` が届く。その
    ///   通知は、子が SIGWINCH を受けて出した出力 (`WINCHED`) より**前に**同じ接続の上で
    ///   届く (= 受けた側が grid を変えてから後続の出力を描ける)
    /// - leader 自身にも届く
    /// - cap `resize-notify-v1` を出さなかった client には届かない (status.query を
    ///   barrier にして、その応答より前に通知が無いことで見る)
    #[test]
    fn serve_resize_notify_precedes_post_resize_output_on_each_connection() {
        let cmd = vec![
            "/bin/bash".into(),
            "--norc".into(),
            "-c".into(),
            "trap 'echo WINCHED' WINCH; echo READY; while :; do sleep 0.05; done".into(),
        ];
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(cmd);

        let mut leader = client_connect_with_retry(&sock_path);
        let (r1, redraw) = do_client_handshake_keep_redraw(&mut leader);
        assert!(r1.leader);
        assert_eq!(
            r1.window_size,
            Some(crate::protocol::messages::ScreenWindowSize { rows: 24, cols: 80 })
        );
        read_until_contains(&mut leader, redraw, b"READY");

        let mut viewer = client_connect_with_retry(&sock_path);
        let r2 = handshake_as(&mut viewer, Mode::Ro);
        assert_eq!(
            r2.window_size,
            Some(crate::protocol::messages::ScreenWindowSize { rows: 24, cols: 80 })
        );

        let mut no_cap = client_connect_with_retry(&sock_path);
        send_control_frame(
            &mut no_cap,
            ControlMessage::HandshakeRequest(HandshakeRequest {
                caps: MVP_CAPS
                    .iter()
                    .filter(|c| **c != "resize-notify-v1")
                    .map(|c| c.to_string())
                    .collect(),
                mode: Mode::Ro,
                exclusive: false,
                detach_others: false,
                token: None,
            }),
        );
        match next_control(&mut no_cap) {
            ControlMessage::HandshakeResponse(r) => {
                assert!(!r.caps.iter().any(|c| c == "resize-notify-v1"));
            }
            other => panic!("expected HandshakeResponse, got {other:?}"),
        }

        send_control_frame(
            &mut leader,
            ControlMessage::Resize(crate::protocol::messages::Resize {
                cols: 100,
                rows: 30,
            }),
        );

        // viewer: 通知より前に届いた出力に WINCHED が無いこと、通知の後に WINCHED が
        // 来ることを見る。
        let mut before_notify = Vec::new();
        let notify = loop {
            let f = Frame::decode_from(&mut viewer).expect("frame");
            if f.ty == TYPE_RAW_DATA {
                before_notify.extend(f.body);
                continue;
            }
            match ControlMessage::decode_from(f.body.as_slice()).expect("decode") {
                ControlMessage::ResizeNotify(n) => break n,
                other => panic!("unexpected control before resize.notify: {other:?}"),
            }
        };
        assert_eq!((notify.cols, notify.rows), (100, 30));
        assert!(
            !before_notify.windows(7).any(|w| w == b"WINCHED"),
            "post-resize output must not precede resize.notify: {:?}",
            String::from_utf8_lossy(&before_notify)
        );
        read_until_contains(&mut viewer, Vec::new(), b"WINCHED");

        // leader 自身にも届く (attach 時の leader.notify 等は読み飛ばす)。
        let leader_notify = loop {
            match next_control(&mut leader) {
                ControlMessage::ResizeNotify(n) => break n,
                ControlMessage::LeaderNotify(_) | ControlMessage::ModeChange(_) => continue,
                other => panic!("unexpected control on leader: {other:?}"),
            }
        };
        assert_eq!((leader_notify.cols, leader_notify.rows), (100, 30));

        // cap の無い client: status.query の応答より前に resize.notify が無い。
        send_control_frame(
            &mut no_cap,
            ControlMessage::StatusQuery(crate::protocol::messages::StatusQuery {}),
        );
        match next_control(&mut no_cap) {
            ControlMessage::StatusResponse(_) => {}
            other => panic!("cap の無い client に通知が届いた: {other:?}"),
        }

        send_control_frame(
            &mut leader,
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            }),
        );
        let _ = handle.join().expect("daemon thread");
    }

    /// RwNoLeader client が leader.request を送ると Rw に遷移して leader を奪取し、
    /// 直後の status.response も変更後の mode / leader flag を返す。
    #[test]
    fn serve_leader_request_transitions_rw_no_leader_and_updates_status() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let r1 = do_client_handshake(&mut s1);
        assert!(r1.leader);
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");

        let mut s2 = client_connect_with_retry(&sock_path);
        let req = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|cap| cap.to_string()).collect(),
            mode: Mode::RwNoLeader,
            exclusive: false,
            detach_others: false,
            token: None,
        });
        Frame::cbor_control(req.encode_to_vec().expect("encode"))
            .encode_to(&mut s2)
            .expect("send handshake");
        s2.flush().expect("flush handshake");
        let response = next_control(&mut s2);
        let r2 = match response {
            ControlMessage::HandshakeResponse(response) => response,
            other => panic!("expected HandshakeResponse, got {other:?}"),
        };
        assert_eq!(r2.mode, Mode::RwNoLeader);
        assert!(!r2.leader);
        discard_attach_redraw(&mut s2);

        Frame::cbor_control(
            ControlMessage::LeaderRequest(crate::protocol::messages::LeaderRequest::default())
                .encode_to_vec()
                .expect("encode leader.request"),
        )
        .encode_to(&mut s2)
        .expect("send leader.request");
        s2.flush().expect("flush leader.request");

        match next_control(&mut s2) {
            ControlMessage::ModeChange(change) => {
                assert_eq!(change.client_mode, Some(Mode::Rw));
            }
            other => panic!("expected ModeChange(Rw), got {other:?}"),
        }
        for stream in [&mut s1, &mut s2] {
            match next_control(stream) {
                ControlMessage::LeaderNotify(notify) => {
                    assert_eq!(notify.client_id, Some(r2.client_id));
                }
                other => panic!("expected LeaderNotify, got {other:?}"),
            }
        }

        Frame::cbor_control(
            ControlMessage::StatusQuery(crate::protocol::messages::StatusQuery {})
                .encode_to_vec()
                .expect("encode status.query"),
        )
        .encode_to(&mut s2)
        .expect("send status.query");
        s2.flush().expect("flush status.query");
        match next_control(&mut s2) {
            ControlMessage::StatusResponse(status) => {
                let old = status
                    .clients
                    .iter()
                    .find(|client| client.client_id == r1.client_id)
                    .expect("old leader in status");
                let requester = status
                    .clients
                    .iter()
                    .find(|client| client.client_id == r2.client_id)
                    .expect("requester in status");
                assert_eq!(old.mode, Mode::Rw);
                assert!(!old.leader);
                assert_eq!(requester.mode, Mode::Rw);
                assert!(requester.leader);
            }
            other => panic!("expected StatusResponse, got {other:?}"),
        }

        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode kill"),
        )
        .encode_to(&mut s2)
        .expect("send kill");
        s2.flush().expect("flush kill");
        let _ = handle.join().expect("daemon thread");
    }

    /// lock acquire は token を返し、mode.change(Locked) を全 client に broadcast。
    #[test]
    fn serve_lock_acquire_grants_and_broadcasts_mode_change() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let r1 = do_client_handshake(&mut s1);
        // s1 accept 時の leader.notify を捨てる
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");

        let mut s2 = client_connect_with_retry(&sock_path);
        let _r2 = do_client_handshake(&mut s2);

        // s1 が lock 取得
        let body = ControlMessage::LockAcquire(crate::protocol::messages::LockAcquire {
            wait: false,
            timeout_abs_ms: None,
            timeout_idle_ms: None,
            process_bound: false,
        })
        .encode_to_vec()
        .expect("encode");
        Frame::cbor_control(body).encode_to(&mut s1).expect("send");
        s1.flush().expect("flush");

        // s1 は lock.response(Acquired, token=...) を受信
        let resp_frame = Frame::decode_from(&mut s1).expect("decode resp");
        let resp = ControlMessage::decode_from(resp_frame.body.as_slice()).expect("decode cbor");
        let token = match resp {
            ControlMessage::LockResponse(lr) => {
                assert_eq!(lr.result, LockResult::Acquired);
                assert_eq!(lr.token.as_ref().map(|t| t.len()), Some(32));
                lr.token.clone()
            }
            other => panic!("expected LockResponse, got {other:?}"),
        };
        assert!(token.is_some());

        // s1 / s2 とも mode.change(Locked, lock_holder=s1.client_id) を受信
        for s in [&mut s1, &mut s2] {
            let mc_frame = Frame::decode_from(s).expect("decode mode.change frame");
            let mc = ControlMessage::decode_from(mc_frame.body.as_slice()).expect("decode mc");
            match mc {
                ControlMessage::ModeChange(c) => {
                    assert_eq!(c.session_mode, SessionMode::Locked);
                    assert_eq!(c.lock_holder, Some(r1.client_id));
                }
                other => panic!("expected ModeChange, got {other:?}"),
            }
        }

        // cleanup
        let body = ControlMessage::Kill(Kill {
            signal: None,
            wait: true,
        })
        .encode_to_vec()
        .expect("encode");
        Frame::cbor_control(body).encode_to(&mut s1).expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// 2 件目の lock acquire は Denied、state 変化なし。
    #[test]
    fn serve_lock_acquire_while_locked_returns_denied() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s1);
        // s1 accept 時の leader.notify を捨てる
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");
        let mut s2 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s2);

        // s1 が lock 取得
        Frame::cbor_control(
            ControlMessage::LockAcquire(crate::protocol::messages::LockAcquire {
                wait: false,
                timeout_abs_ms: None,
                timeout_idle_ms: None,
                process_bound: false,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        // s1 が response + mode.change を受け取る、s2 が mode.change を受け取る
        let _ = Frame::decode_from(&mut s1).expect("response");
        let _ = Frame::decode_from(&mut s1).expect("mode.change s1");
        let _ = Frame::decode_from(&mut s2).expect("mode.change s2");

        // s2 が lock 取得試行 (= 拒否される)
        Frame::cbor_control(
            ControlMessage::LockAcquire(crate::protocol::messages::LockAcquire {
                wait: false,
                timeout_abs_ms: None,
                timeout_idle_ms: None,
                process_bound: false,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send");
        s2.flush().expect("flush");
        let resp_frame = Frame::decode_from(&mut s2).expect("resp");
        let resp = ControlMessage::decode_from(resp_frame.body.as_slice()).expect("decode");
        match resp {
            ControlMessage::LockResponse(lr) => {
                assert_eq!(lr.result, LockResult::Denied);
                assert!(lr.token.is_none());
            }
            other => panic!("expected LockResponse(Denied), got {other:?}"),
        }

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// lock release は token 一致で成功、mode.change(Rw) を broadcast。
    #[test]
    fn serve_lock_release_clears_state() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s1);
        // s1 accept 時の leader.notify を捨てる
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");

        // acquire
        Frame::cbor_control(
            ControlMessage::LockAcquire(crate::protocol::messages::LockAcquire {
                wait: false,
                timeout_abs_ms: None,
                timeout_idle_ms: None,
                process_bound: false,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let resp_frame = Frame::decode_from(&mut s1).expect("resp");
        let token = match ControlMessage::decode_from(resp_frame.body.as_slice()).expect("decode") {
            ControlMessage::LockResponse(lr) => lr.token.expect("token"),
            o => panic!("expected LockResponse, got {o:?}"),
        };
        // mode.change(Locked) は捨てる
        let _ = Frame::decode_from(&mut s1).expect("mode.change locked");

        // release
        Frame::cbor_control(
            ControlMessage::LockRelease(crate::protocol::messages::LockRelease {
                token: token.clone(),
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");

        // mode.change(Rw, lock_holder=None) を受信
        let mc_frame = Frame::decode_from(&mut s1).expect("mode.change rw");
        match ControlMessage::decode_from(mc_frame.body.as_slice()).expect("decode") {
            ControlMessage::ModeChange(c) => {
                assert_eq!(c.session_mode, SessionMode::Rw);
                assert!(c.lock_holder.is_none());
            }
            o => panic!("expected ModeChange, got {o:?}"),
        }

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// leader が detach すると、次の rw client に cascade + leader.notify broadcast。
    #[test]
    fn serve_leader_cascades_on_detach() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let r1 = do_client_handshake(&mut s1);
        assert!(r1.leader);
        let mut s2 = client_connect_with_retry(&sock_path);
        let r2 = do_client_handshake(&mut s2);
        assert!(!r2.leader);

        // s2 は s1 が leader になった瞬間の leader.notify を 1 つ受け取る (= s1 accept 時の broadcast)
        // ※ s1 自身も自分の leader.notify を 1 つ受け取る。これらを先に捨てる。
        // s1 については s2 accept 時の broadcast が起きない (s2 は leader にならないので) ことを利用し、
        // s1 が受け取る leader.notify は s1 accept 時の 1 件のみ。
        let nf = Frame::decode_from(&mut s1).expect("s1 leader.notify");
        match ControlMessage::decode_from(nf.body.as_slice()).expect("decode") {
            ControlMessage::LeaderNotify(n) => assert_eq!(n.client_id, Some(r1.client_id)),
            o => panic!("expected LeaderNotify, got {o:?}"),
        }

        // s1 を detach (= leader 抜ける)
        Frame::cbor_control(
            ControlMessage::Detach(Detach {
                target: DetachTarget::Myself,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        drop(s1);

        // s2 が新 leader として通知される (cascade)
        let nf2 = Frame::decode_from(&mut s2).expect("s2 cascade notify");
        match ControlMessage::decode_from(nf2.body.as_slice()).expect("decode") {
            ControlMessage::LeaderNotify(n) => assert_eq!(n.client_id, Some(r2.client_id)),
            o => panic!("expected LeaderNotify(cascade), got {o:?}"),
        }

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send");
        s2.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// 非 leader が resize すると error 返却、子 pty は変化しない。
    #[test]
    fn serve_non_leader_resize_gets_error() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s1);
        // s1 leader.notify を捨てる
        let _ = Frame::decode_from(&mut s1).expect("leader notify");

        let mut s2 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s2);
        // s2 は leader でないので leader.notify broadcast を受けない (became_leader=false)

        // s2 が resize 送信
        Frame::cbor_control(
            ControlMessage::Resize(crate::protocol::messages::Resize {
                cols: 100,
                rows: 30,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send");
        s2.flush().expect("flush");

        // s2 が error を受信
        let ef = Frame::decode_from(&mut s2).expect("error");
        match ControlMessage::decode_from(ef.body.as_slice()).expect("decode") {
            ControlMessage::Error(e) => {
                assert_eq!(e.code, ErrorCode::ModeNotLeader);
            }
            o => panic!("expected Error, got {o:?}"),
        }

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    // ---- status.query ----

    /// status.query は session 状態 (clients/leader/lock) を返す。
    #[test]
    fn serve_status_query_returns_current_state() {
        use crate::protocol::messages::StatusQuery;

        let (sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let r1 = do_client_handshake(&mut s1);
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify"); // 捨て

        // s1 が status.query
        Frame::cbor_control(
            ControlMessage::StatusQuery(StatusQuery {})
                .encode_to_vec()
                .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");

        let resp_frame = Frame::decode_from(&mut s1).expect("status response");
        match ControlMessage::decode_from(resp_frame.body.as_slice()).expect("decode") {
            ControlMessage::StatusResponse(sr) => {
                assert_eq!(sr.session_id, sid);
                assert!(sr.child_pid.is_some(), "child must still be alive");
                assert_eq!(sr.clients.len(), 1);
                assert_eq!(sr.clients[0].client_id, r1.client_id);
                assert!(sr.clients[0].leader);
                assert!(sr.lock_holder.is_none());
            }
            o => panic!("expected StatusResponse, got {o:?}"),
        }

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    // ---- DR-0013 Phase A: attach redraw integration ----

    /// DR-0013 §4 Phase A integration test:
    /// 子 PTY が "ATTACH_TEST_OK" を出力した後に **新規** client が attach した時、
    /// daemon は handshake response 直後に `state_formatted()` 由来の redraw を
    /// 1 frame で送る。redraw 内に "ATTACH_TEST_OK" が含まれていれば、画面状態が
    /// 正本化されていることが確認できる (= "attach がほぼ機能しない" の解消)。
    ///
    /// 旧実装 (= screen state 不在) では client は子 PTY の現状画面を取れず、
    /// 子 (= claude TUI 等) が再描画してくれるまで blank だった。本テストが pass
    /// することは Phase A の最重要 acceptance criterion。
    #[test]
    fn serve_attach_redraw_includes_pre_attach_output() {
        // bash で固有 marker を出してから 30 秒 sleep。1st client は marker を
        // 読み取って detach、2nd client は attach 直後の redraw に marker が
        // 含まれることを確認する。
        let cmd = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'ATTACH_TEST_OK\\r\\n'; sleep 30".into(),
        ];
        let (_, sock_path, _dir, handle) = spawn_serve_thread(cmd);

        // 1st client: marker を読み取って detach
        let mut s1 = client_connect_with_retry(&sock_path);
        let (_r1, redraw) = do_client_handshake_keep_redraw(&mut s1);
        // leader.notify を discard
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");
        // 子の output を marker が来るまで待つ (= screen state に反映される時間も稼ぐ)
        read_until_contains(&mut s1, redraw, b"ATTACH_TEST_OK");
        // 1st client は drop (= detach)、daemon は state を保持し続ける
        drop(s1);

        // daemon が detach を観測して state が安定するまで短時間待機。
        std::thread::sleep(Duration::from_millis(100));

        // 2nd client: 新規 attach。do_client_handshake が attach redraw raw_data
        // frame を 1 つ読み捨てているので、その frame body 内に marker が含まれて
        // いるかを確認するため、本 test では handshake response の直後の frame を
        // 自前で取り出す形に分解する。
        let mut s2 = client_connect_with_retry(&sock_path);
        // handshake は手動で送って response と redraw を別々に取る。
        let req = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|s| s.to_string()).collect(),
            mode: Mode::Rw,
            exclusive: false,
            detach_others: false,
            token: None,
        });
        Frame::cbor_control(req.encode_to_vec().expect("encode"))
            .encode_to(&mut s2)
            .expect("send handshake");
        s2.flush().expect("flush");
        // handshake response
        let resp_frame = Frame::decode_from(&mut s2).expect("response");
        match ControlMessage::decode_from(resp_frame.body.as_slice()).expect("decode") {
            ControlMessage::HandshakeResponse(_) => {}
            o => panic!("expected HandshakeResponse, got {o:?}"),
        }
        // attach redraw (raw_data): body 内に marker が含まれることを assert
        let redraw_frame = Frame::decode_from(&mut s2).expect("redraw");
        assert_eq!(
            redraw_frame.ty,
            crate::protocol::TYPE_RAW_DATA,
            "expected attach redraw raw_data frame"
        );
        assert!(
            redraw_frame
                .body
                .windows(b"ATTACH_TEST_OK".len())
                .any(|w| w == b"ATTACH_TEST_OK"),
            "redraw bytes should contain pre-attach marker; got {:?}",
            String::from_utf8_lossy(&redraw_frame.body)
        );

        // cleanup: s2 から kill 送信 → daemon 終了
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send");
        s2.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// DR-0013 §4 Phase A: alt screen 中の attach 復元。
    /// 子 PTY が alt screen に入って描画した状態で 2nd client が attach した時、
    /// redraw の冒頭が `\x1b[?1049h` で始まり (= PoC §2 で発覚した alt flag 欠落
    /// 補完の検証)、続く state_formatted で画面内容も復元される。
    #[test]
    fn serve_attach_redraw_preserves_alt_screen_flag() {
        let cmd = vec![
            "/bin/sh".into(),
            "-c".into(),
            // alt screen に入って "ALT_MARKER" を描画してから 30 秒 sleep。
            // printf で alt screen on (= \033[?1049h)、その後 marker。
            "printf '\\033[?1049hALT_MARKER\\r\\n'; sleep 30".into(),
        ];
        let (_, sock_path, _dir, handle) = spawn_serve_thread(cmd);

        // 1st client: marker を読み取って detach。
        let mut s1 = client_connect_with_retry(&sock_path);
        let (_r1, redraw) = do_client_handshake_keep_redraw(&mut s1);
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");
        read_until_contains(&mut s1, redraw, b"ALT_MARKER");
        drop(s1);

        std::thread::sleep(Duration::from_millis(100));

        // 2nd client: 新規 attach。
        let mut s2 = client_connect_with_retry(&sock_path);
        let req = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|s| s.to_string()).collect(),
            mode: Mode::Rw,
            exclusive: false,
            detach_others: false,
            token: None,
        });
        Frame::cbor_control(req.encode_to_vec().expect("encode"))
            .encode_to(&mut s2)
            .expect("send handshake");
        s2.flush().expect("flush");
        let _ = Frame::decode_from(&mut s2).expect("response");
        let redraw_frame = Frame::decode_from(&mut s2).expect("redraw");
        assert_eq!(redraw_frame.ty, crate::protocol::TYPE_RAW_DATA);
        // 冒頭が `\x1b[?1049h` で始まる (= alt flag 補完が wrapper で 1 行追加されている)
        assert!(
            redraw_frame.body.starts_with(b"\x1b[?1049h"),
            "alt screen redraw should start with ?1049h, got: {:?}",
            String::from_utf8_lossy(&redraw_frame.body[..redraw_frame.body.len().min(32)])
        );
        // marker も含まれる (= state_formatted が cell 内容を保持)
        assert!(
            redraw_frame
                .body
                .windows(b"ALT_MARKER".len())
                .any(|w| w == b"ALT_MARKER"),
            "redraw bytes should contain alt screen marker"
        );

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send");
        s2.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    // ---- tail.request ----

    /// 次の control message frame を待ち、raw_data frame は skip して返す。
    fn next_control(s: &mut UnixStream) -> ControlMessage {
        loop {
            let f = Frame::decode_from(s).expect("frame");
            if f.ty == TYPE_CBOR_CONTROL {
                return ControlMessage::decode_from(f.body.as_slice()).expect("decode");
            }
            // raw_data は skip
        }
    }

    /// 子 PTY 出力を `target` 含むまで読み込む。
    ///
    /// `redraw` には handshake 直後の attach 復元 redraw body
    /// ([`do_client_handshake_keep_redraw`] の戻り値) を渡す。attach 前の子出力は
    /// redraw に、attach 後の子出力は live raw_data に載るので、両者を連結した
    /// ものが「attach 以降に client が観測した子の画面」になる。
    fn read_until_contains(s: &mut UnixStream, redraw: Vec<u8>, target: &[u8]) {
        let mut got = redraw;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !got.windows(target.len()).any(|w| w == target) {
            if std::time::Instant::now() > deadline {
                panic!("read_until_contains: timed out waiting for {target:?}");
            }
            let f = Frame::decode_from(s).expect("frame");
            if f.ty == TYPE_RAW_DATA {
                got.extend(f.body);
            }
        }
    }

    /// tail.request(follow=false) は scrollback を 1 個の TailData +
    /// TailEnd(Eof) で返す。
    #[test]
    fn serve_tail_request_no_follow_dumps_buffer() {
        use crate::protocol::messages::TailRequest;

        let cmd = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf hello; sleep 30".into(),
        ];
        let (_, sock_path, _dir, handle) = {
            let dir = make_temp_socket_dir();
            let session_id = "demo".to_string();
            let sock_path = dir.path().join("test.sock");
            let cfg = DaemonConfig::new(session_id.clone(), sock_path.clone(), cmd);
            let session = Session::start(cfg).expect("start");
            let h = std::thread::spawn(move || session.serve());
            (session_id, sock_path, dir, h)
        };

        let mut s = client_connect_with_retry(&sock_path);
        let (_r, redraw) = do_client_handshake_keep_redraw(&mut s);
        let _ = Frame::decode_from(&mut s).expect("leader.notify");

        // 子の "hello" が到着するまで raw_data を読む
        read_until_contains(&mut s, redraw, b"hello");

        // tail.request (follow=false)
        Frame::cbor_control(
            ControlMessage::TailRequest(TailRequest {
                since_ms: None,
                since_strict: false,
                follow: false,
                strip_ansi: false,
                last_bytes: None,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");

        match next_control(&mut s) {
            ControlMessage::TailData(td) => {
                assert!(
                    td.bytes.windows(5).any(|w| w == b"hello"),
                    "TailData should contain 'hello', got {:?}",
                    String::from_utf8_lossy(&td.bytes)
                );
            }
            o => panic!("expected TailData, got {o:?}"),
        }
        match next_control(&mut s) {
            ControlMessage::TailEnd(te) => {
                assert_eq!(te.reason, TailEndReason::Eof);
            }
            o => panic!("expected TailEnd, got {o:?}"),
        }

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// tail follow=true な client は子 PTY exit 時に TailEnd(ChildExited) を受信する。
    #[test]
    fn serve_tail_follow_receives_tail_end_on_child_exit() {
        use crate::protocol::messages::TailRequest;

        // 子は短時間で exit する `/bin/sh -c "sleep 0.2"` を使う
        let cmd = vec!["/bin/sh".into(), "-c".into(), "sleep 0.2".into()];
        let dir = make_temp_socket_dir();
        let sock_path = dir.path().join("test.sock");
        let cfg = DaemonConfig::new("demo", sock_path.clone(), cmd);
        let session = Session::start(cfg).expect("start");
        let handle = std::thread::spawn(move || session.serve());

        let mut s = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s);
        let _ = Frame::decode_from(&mut s).expect("leader.notify");

        // tail follow=true で subscribe
        Frame::cbor_control(
            ControlMessage::TailRequest(TailRequest {
                since_ms: None,
                since_strict: false,
                follow: true,
                strip_ansi: false,
                last_bytes: None,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");

        // 子 exit までに来る何らかの frame の中で TailEnd(ChildExited) を待つ
        let mut got_child_exited = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match next_control(&mut s) {
                ControlMessage::TailEnd(te) => {
                    if te.reason == TailEndReason::ChildExited {
                        got_child_exited = true;
                        break;
                    }
                }
                _ => continue,
            }
        }
        assert!(got_child_exited, "expected TailEnd(ChildExited)");

        let _ = handle.join().expect("daemon thread");
    }

    /// 子が **tail.request 到着前後に exit する** 極短命ケースでも
    /// TailEnd(ChildExited) が届く。
    ///
    /// 上の `serve_tail_follow_receives_tail_end_on_child_exit` は子が 0.2 秒
    /// 生きるため、subscription 登録が子 exit に先行するのが通常で、race 窓に
    /// 入るのは負荷次第 (= ubuntu CI でだけ落ちる flaky だった)。子を 5ms に
    /// 縮めると窓へ確実に入り、修正前は 10/10 で
    /// `UnexpectedEof("size header")` を再現した (= 子 exit 検出が client frame
    /// 処理より先に serve_loop を抜け、tail.request が捨てられて follower 0 件で
    /// TailEnd が誰にも送られない)。本 test はその回帰を固定する。
    #[test]
    fn serve_tail_follow_receives_tail_end_when_child_exits_immediately() {
        use crate::protocol::messages::TailRequest;

        let cmd = vec!["/bin/sh".into(), "-c".into(), "sleep 0.005".into()];
        let dir = make_temp_socket_dir();
        let sock_path = dir.path().join("test.sock");
        let cfg = DaemonConfig::new("demo", sock_path.clone(), cmd);
        let session = Session::start(cfg).expect("start");
        let handle = std::thread::spawn(move || session.serve());

        let mut s = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s);
        let _ = Frame::decode_from(&mut s).expect("leader.notify");

        Frame::cbor_control(
            ControlMessage::TailRequest(TailRequest {
                since_ms: None,
                since_strict: false,
                follow: true,
                strip_ansi: false,
                last_bytes: None,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");

        let mut got_child_exited = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match next_control(&mut s) {
                ControlMessage::TailEnd(te) => {
                    if te.reason == TailEndReason::ChildExited {
                        got_child_exited = true;
                        break;
                    }
                }
                _ => continue,
            }
        }
        assert!(
            got_child_exited,
            "expected TailEnd(ChildExited) even when the child exits immediately"
        );

        let _ = handle.join().expect("daemon thread");
    }

    // wait は daemon protocol 層に message / handler を持たない (DR-0006 §9)。
    // state-based wait は CLI 側で screen.snapshot.request を polling する。

    /// tail.request(follow=true) は subscription を TailFollow に
    /// 切り替え、以降の master 出力は TailData として届く。
    #[test]
    fn serve_tail_request_follow_switches_subscription() {
        use crate::protocol::messages::TailRequest;

        // s1 = Rw (input 送信用)、s2 = Rw → TailFollow (受信検証用)
        let cmd = vec!["/bin/sh".into(), "-c".into(), "cat".into()]; // stdin → stdout echo
        let (_, sock_path, _dir, handle) = {
            let dir = make_temp_socket_dir();
            let session_id = "demo".to_string();
            let sock_path = dir.path().join("test.sock");
            let cfg = DaemonConfig::new(session_id.clone(), sock_path.clone(), cmd);
            let session = Session::start(cfg).expect("start");
            let h = std::thread::spawn(move || session.serve());
            (session_id, sock_path, dir, h)
        };

        let mut s1 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s1);
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");

        let mut s2 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s2);

        // s2 が tail.request(follow=true)
        Frame::cbor_control(
            ControlMessage::TailRequest(TailRequest {
                since_ms: None,
                since_strict: false,
                follow: true,
                strip_ansi: false,
                last_bytes: None,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send");
        s2.flush().expect("flush");

        // s1 が "hi\n" を送る → cat が echo → master 出力 → s2 へ TailData
        // (s1 自体は terminal echo + cat echo の二重で見るが、test では s2 のみ確認)
        Frame::raw_data(b"hi\n".to_vec())
            .encode_to(&mut s1)
            .expect("write s1");
        s1.flush().expect("flush");

        // s2 が TailData (含 "hi") を受信
        let mut got = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if std::time::Instant::now() > deadline {
                panic!("timed out waiting for TailData with 'hi'");
            }
            match next_control(&mut s2) {
                ControlMessage::TailData(td) => {
                    got.extend(td.bytes);
                    if got.windows(2).any(|w| w == b"hi") {
                        break;
                    }
                }
                ControlMessage::ModeChange(_) | ControlMessage::LeaderNotify(_) => continue,
                o => panic!("unexpected: {o:?}"),
            }
        }

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    // ---- byte bound backpressure ----

    /// deadline 付き thread join (= ignored test 用)。
    ///
    /// daemon serve thread を素の `JoinHandle::join` で待つと、serve が wedge した
    /// 場合に **無限ハング**する (= 2026-05-28 ubuntu CI で 6h timeout を観測した構造)。
    /// watcher thread 経由で join し `recv_timeout` で deadline を被せる。timeout 時は
    /// message 付き panic で fail させる (= thread は leak するが process 終了で回収)。
    fn join_with_deadline<T: Send + 'static>(
        handle: std::thread::JoinHandle<T>,
        timeout: Duration,
        what: &str,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(handle.join());
        });
        match rx.recv_timeout(timeout) {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => panic!("{what}: joined thread panicked"),
            Err(_) => panic!(
                "{what}: thread did not finish within {timeout:?} (= 無限ハング防止のため deadline fail)"
            ),
        }
    }

    /// client_buffer_bytes を超過すると当該 client は backpressure.disconnect
    /// で切断され、socket は close される。他の client は影響を受けず通常動作。
    #[test]
    #[ignore = "yes(1) + 実 PTY を使うため負荷の高い環境で実行時間が伸びる。ローカル / CI とも `cargo test -- --ignored` で実行する"]
    fn serve_backpressure_disconnects_slow_client() {
        // yes(1) は "y\n" を fast loop で出力 → 子 PTY master に大量の bytes が積まれる
        let yes_path = if std::path::Path::new("/usr/bin/yes").exists() {
            "/usr/bin/yes"
        } else {
            "/bin/yes"
        };
        let dir = make_temp_socket_dir();
        let sock_path = dir.path().join("test.sock");
        let mut cfg = DaemonConfig::new("demo", sock_path.clone(), vec![yes_path.into()]);
        // 小さくして即超過させる。ただし **子 PTY の読み取り chunk (8 KiB) より大きく**
        // 取る必要がある: 単一 frame が limit を超えると「queue が空でも受け入れられない」
        // 状態になり、backpressure ではなく「そもそも誰も attach できない」ことの検証に
        // すり替わる (= 2026-07-26 に ubuntu CI の 31s hang の真因として特定)。
        // 12 KiB なら 1 frame (8 KiB + header) は通り、2 frame 目で超過する。
        cfg.client_buffer_bytes = 12 * 1024;
        let session = Session::start(cfg).expect("start");
        let handle = std::thread::spawn(move || session.serve());

        // client 1: rw、handshake のみ。socket を読まずに放置 → backpressure 対象
        let mut slow = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut slow);
        // 注: leader.notify は来るはずだが、CI Linux 等で yes 出力が先に queue を
        // 埋めて daemon が即 backpressure disconnect する場合、leader.notify を
        // 受信する前に shutdown される race がある。本 test の意図は「backpressure で
        // disconnect されること」なので leader.notify 受信は optional 扱い。
        let _ = Frame::decode_from(&mut slow);

        // client 2: rw、こちらも attach するが「ちゃんと recv する側」として機能
        // させたい。試験安定化のためここでも何も読まない (= daemon は data を broadcast
        // し、slow が overflow したら disconnect する)。
        // 注: 本 test では `他 client が動き続けること` までは検証せず、`slow が
        // 切断されること` だけ確認する。

        // 子 yes の出力が daemon の broadcast loop を経て slow の送信 queue に
        // 積まれる。slow が socket を読まないと OS socket buffer が埋まる
        // → serve loop の write が EAGAIN で残る → queued_bytes 増加 → buffer_limit
        // 超過 → daemon が slow を切る (socket close)。
        // よってここでは「しばらく読まずに放置」してから socket を drain、最後に EOF。
        // しばらく放置 → daemon が backpressure 検知して shutdown するはず
        std::thread::sleep(Duration::from_secs(1));

        // socket を nonblocking にして drain。EOF (= read returns 0) を待つ。
        slow.set_nonblocking(true).expect("set_nonblocking");
        let mut tmpbuf = [0u8; 8192];
        let mut total_read = 0usize;
        let mut eof_detected = false;
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            match std::io::Read::read(&mut slow, &mut tmpbuf) {
                Ok(0) => {
                    eof_detected = true;
                    break;
                }
                Ok(n) => {
                    total_read += n;
                    if total_read > 1024 * 1024 {
                        panic!("slow client received >1 MiB; backpressure didn't kick in");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // まだ shutdown されていない → 少し待って再試行
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => {
                    eof_detected = true;
                    break;
                }
            }
        }
        assert!(
            eof_detected,
            "slow client should be disconnected (EOF on read); total_read = {total_read}"
        );

        // cleanup: daemon は yes 子を抱えたまま slow disconnect 後も alive のはず
        // (= 子 PTY 出力は scrollback に積まれるだけ)。kill 子で daemon 終了。
        let _ = nix::sys::signal::kill(
            // yes child is still running; we have no direct PID, rely on daemon kill
            nix::unistd::Pid::from_raw(-1),
            None,
        );
        // 別 client で kill を送れば確実
        let mut k = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut k);
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut k)
        .expect("send kill");
        k.flush().expect("flush");
        // 無限ハング防止: まさに本 test が CI で 6h hang した
        // join 箇所。deadline 超過は fail で落とす (= ハングさせない)。
        let _ = join_with_deadline(handle, Duration::from_secs(30), "backpressure daemon serve");
    }

    /// 読まない client (= SIGSTOP された `hyoui attach` 相当) を抱えたまま子が大量出力
    /// して exit しても、daemon は当該 client を bounded time で切り、子を回収して
    /// serve を終える (= 読まない client への送信で serve が戻らず、子が zombie のまま残る
    /// 事象の回帰)。client socket は test 終了まで close も read もしない。
    #[test]
    #[ignore = "実 PTY + 子の大量出力を使うため `cargo test -- --ignored` で実行する"]
    fn serve_reaps_child_while_client_never_reads() {
        let dir = make_temp_socket_dir();
        let sock_path = dir.path().join("test.sock");
        let mut cfg = DaemonConfig::new(
            "demo",
            sock_path.clone(),
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "sleep 0.5; head -c 4000000 /dev/zero | tr '\\0' y; exit 7".into(),
            ],
        );
        cfg.client_buffer_bytes = 12 * 1024;
        let session = Session::start(cfg).expect("start");
        let handle = std::thread::spawn(move || session.serve());

        let mut stuck = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut stuck);

        let result =
            join_with_deadline(handle, Duration::from_secs(30), "serve with unread client");
        assert_eq!(
            result.expect("serve"),
            7,
            "子の exit code を回収して serve が返る"
        );
        drop(stuck);
    }

    // ---- authorization / token / signal / silent skip ----

    #[test]
    fn constant_time_eq_basics() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(constant_time_eq(b"", b""));
    }

    /// DR-0012: signal name string から nix `Signal` を解決する helper の挙動。
    /// 正規 SIG-prefix 大文字を受理、未知 name / 小文字 / 略名 / 数値は reject。
    #[test]
    fn signal_name_to_nix_signal_accepts_canonical_names() {
        // 正規表記 (SIG-prefix 大文字) は受理
        assert!(
            signal_name_to_nix_signal("SIGTERM").is_some(),
            "SIGTERM is canonical"
        );
        assert!(
            signal_name_to_nix_signal("SIGINT").is_some(),
            "SIGINT is canonical"
        );
        assert!(
            signal_name_to_nix_signal("SIGKILL").is_some(),
            "SIGKILL is canonical"
        );
        assert!(
            signal_name_to_nix_signal("SIGUSR1").is_some(),
            "SIGUSR1 portable"
        );
        // 略名・小文字・数値は reject
        assert!(
            signal_name_to_nix_signal("TERM").is_none(),
            "略名 TERM は reject"
        );
        assert!(
            signal_name_to_nix_signal("sigterm").is_none(),
            "小文字 sigterm は reject"
        );
        assert!(
            signal_name_to_nix_signal("15").is_none(),
            "数値 15 は reject"
        );
        assert!(
            signal_name_to_nix_signal("SIGBOGUS").is_none(),
            "未知 name は reject"
        );
    }

    /// DR-0012: BSD-specific signal (SIGINFO 等) は Linux daemon では nix の
    /// `Signal::SIGINFO` variant が未定義のため自動 reject される。
    /// (= name-based wire の cross-OS フォールバック挙動の sanity check)
    #[test]
    #[cfg(target_os = "linux")]
    fn signal_name_to_nix_signal_rejects_bsd_specific_on_linux() {
        // SIGINFO は macOS / *BSD 専用。Linux では nix が variant を出さないので
        // None になる (= signal.invalid で reject される)。
        assert!(
            signal_name_to_nix_signal("SIGINFO").is_none(),
            "SIGINFO on Linux must be rejected"
        );
    }

    /// Ro client が Kill を送ると mode.not-allowed エラーが返り、
    /// session は継続する。
    #[test]
    fn serve_ro_client_kill_rejected() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        // s1 = Rw (session 維持用)
        let mut s1 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s1);
        let _ = Frame::decode_from(&mut s1).expect("leader.notify");

        // s2 = Ro (Kill 試行)
        let mut s2 = client_connect_with_retry(&sock_path);
        let req = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|s| s.to_string()).collect(),
            mode: Mode::Ro,
            exclusive: false,
            detach_others: false,
            token: None,
        });
        let body = req.encode_to_vec().expect("encode");
        Frame::cbor_control(body).encode_to(&mut s2).expect("send");
        s2.flush().expect("flush");
        let _ = Frame::decode_from(&mut s2).expect("handshake response"); // discard
        discard_attach_redraw(&mut s2);
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send kill");
        s2.flush().expect("flush");

        // s2 が error を受信
        let ef = Frame::decode_from(&mut s2).expect("error response");
        match ControlMessage::decode_from(ef.body.as_slice()).expect("decode") {
            ControlMessage::Error(e) => {
                assert_eq!(e.code, ErrorCode::ModeNotAllowed);
            }
            o => panic!("expected Error, got {o:?}"),
        }

        // s1 から正規 Kill で session 終了
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// DR-0012: 未知 signal name を Kill / Signal で送ると signal.invalid を返す。
    #[test]
    fn serve_signal_unknown_name_rejected() {
        use crate::protocol::messages::Signal as ProtoSignal;
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());
        let mut s = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s);
        let _ = Frame::decode_from(&mut s).expect("leader.notify");

        Frame::cbor_control(
            ControlMessage::Signal(ProtoSignal {
                signal: "SIGBOGUS".into(),
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");

        let ef = Frame::decode_from(&mut s).expect("error");
        match ControlMessage::decode_from(ef.body.as_slice()).expect("decode") {
            ControlMessage::Error(e) => assert_eq!(e.code, ErrorCode::SignalInvalid),
            o => panic!("expected Error, got {o:?}"),
        }

        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// `expected_token` 設定時に token mismatch で handshake が拒否される。
    #[test]
    fn serve_handshake_token_mismatch_rejected() {
        let dir = make_temp_socket_dir();
        let sock_path = dir.path().join("test.sock");
        let mut cfg = DaemonConfig::new("demo", sock_path.clone(), long_running_cmd());
        cfg.expected_token = Some("secret-xyz".into());
        let session = Session::start(cfg).expect("start");
        let handle = std::thread::spawn(move || session.serve());

        let mut s = client_connect_with_retry(&sock_path);
        let req = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|s| s.to_string()).collect(),
            mode: Mode::Rw,
            exclusive: false,
            detach_others: false,
            token: Some("wrong-token".into()),
        });
        let body = req.encode_to_vec().expect("encode");
        Frame::cbor_control(body).encode_to(&mut s).expect("send");
        s.flush().expect("flush");

        // daemon は auth.token-mismatch error を返し、socket を切る
        let ef = Frame::decode_from(&mut s).expect("error");
        match ControlMessage::decode_from(ef.body.as_slice()).expect("decode") {
            ControlMessage::Error(e) => assert_eq!(e.code, ErrorCode::AuthTokenMismatch),
            o => panic!("expected Error, got {o:?}"),
        }

        // 正しい token で接続できることも確認
        let mut s2 = client_connect_with_retry(&sock_path);
        let req2 = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|s| s.to_string()).collect(),
            mode: Mode::Rw,
            exclusive: false,
            detach_others: false,
            token: Some("secret-xyz".into()),
        });
        let body2 = req2.encode_to_vec().expect("encode");
        Frame::cbor_control(body2).encode_to(&mut s2).expect("send");
        s2.flush().expect("flush");
        let resp = Frame::decode_from(&mut s2).expect("response");
        match ControlMessage::decode_from(resp.body.as_slice()).expect("decode") {
            ControlMessage::HandshakeResponse(_) => {} // OK
            o => panic!("expected HandshakeResponse, got {o:?}"),
        }
        // cleanup: leader.notify を捨てて kill
        let _ = Frame::decode_from(&mut s2);
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send");
        s2.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    // ---- regression: lock / mode ----

    /// LockAcquire(wait=true) で holder ありの場合、
    /// **1 frame だけ** (LockResponse Denied) を返す (= Error と LockResponse の
    /// 2 frame だった旧版が直っているか確認)。
    #[test]
    fn serve_lock_acquire_wait_returns_single_frame() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s1);
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");

        let mut s2 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s2);

        // s1 が lock 取得
        Frame::cbor_control(
            ControlMessage::LockAcquire(crate::protocol::messages::LockAcquire {
                wait: false,
                timeout_abs_ms: None,
                timeout_idle_ms: None,
                process_bound: false,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        // s1 が LockResponse (Acquired) + ModeChange、s2 が ModeChange
        let _ = Frame::decode_from(&mut s1).expect("s1 lock resp");
        let _ = Frame::decode_from(&mut s1).expect("s1 mode change");
        let _ = Frame::decode_from(&mut s2).expect("s2 mode change");

        // s2 が wait=true で lock acquire 試行
        Frame::cbor_control(
            ControlMessage::LockAcquire(crate::protocol::messages::LockAcquire {
                wait: true,
                timeout_abs_ms: None,
                timeout_idle_ms: None,
                process_bound: false,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send");
        s2.flush().expect("flush");

        // s2 は 1 frame だけ受信、それは LockResponse(Denied)
        let resp = next_control(&mut s2);
        match resp {
            ControlMessage::LockResponse(lr) => {
                assert_eq!(lr.result, LockResult::Denied);
                assert!(lr.token.is_none());
            }
            o => panic!("expected single LockResponse(Denied), got {o:?}"),
        }

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// RwNoLeader client が Kill を送ると mode.not-allowed エラー。
    #[test]
    fn serve_rw_no_leader_kill_rejected() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        // session 維持用 Rw client
        let mut s1 = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut s1);
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");

        // RwNoLeader client
        let mut s2 = client_connect_with_retry(&sock_path);
        let req = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|s| s.to_string()).collect(),
            mode: Mode::RwNoLeader,
            exclusive: false,
            detach_others: false,
            token: None,
        });
        let body = req.encode_to_vec().expect("encode");
        Frame::cbor_control(body).encode_to(&mut s2).expect("send");
        s2.flush().expect("flush");
        let _ = Frame::decode_from(&mut s2).expect("s2 handshake resp");
        discard_attach_redraw(&mut s2);

        // s2 (RwNoLeader) が Kill 試行 → mode.not-allowed
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send");
        s2.flush().expect("flush");

        let ef = Frame::decode_from(&mut s2).expect("error");
        match ControlMessage::decode_from(ef.body.as_slice()).expect("decode") {
            ControlMessage::Error(e) => assert_eq!(e.code, ErrorCode::ModeNotAllowed),
            o => panic!("expected mode.not-allowed Error, got {o:?}"),
        }

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// 自己 LockAcquire は idempotent — 同じ client が既に lock を保持している
    /// 状態で再度 LockAcquire を送ると、Denied ではなく Acquired を返し、token は
    /// 初回と同じものを返す (= 新発行しない)。mode.change broadcast は発生しない。
    #[test]
    fn serve_lock_acquire_is_idempotent_for_self_holder() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s1 = client_connect_with_retry(&sock_path);
        let _r1 = do_client_handshake(&mut s1);
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");

        // s1 が lock 取得 (1 回目)
        Frame::cbor_control(
            ControlMessage::LockAcquire(crate::protocol::messages::LockAcquire {
                wait: false,
                timeout_abs_ms: None,
                timeout_idle_ms: None,
                process_bound: false,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");

        let resp1_frame = Frame::decode_from(&mut s1).expect("decode resp1");
        let token1 = match ControlMessage::decode_from(resp1_frame.body.as_slice()).expect("decode")
        {
            ControlMessage::LockResponse(lr) => {
                assert_eq!(lr.result, LockResult::Acquired);
                lr.token.expect("first acquire returns token")
            }
            o => panic!("expected LockResponse(Acquired), got {o:?}"),
        };
        // mode.change(Locked) は捨てる
        let _ = Frame::decode_from(&mut s1).expect("mode.change locked");

        // s1 が同じ lock を再取得 (= idempotent)
        Frame::cbor_control(
            ControlMessage::LockAcquire(crate::protocol::messages::LockAcquire {
                wait: false,
                timeout_abs_ms: None,
                timeout_idle_ms: None,
                process_bound: false,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");

        let resp2_frame = Frame::decode_from(&mut s1).expect("decode resp2");
        let token2 = match ControlMessage::decode_from(resp2_frame.body.as_slice()).expect("decode")
        {
            ControlMessage::LockResponse(lr) => {
                assert_eq!(
                    lr.result,
                    LockResult::Acquired,
                    "self-reacquire must succeed (idempotent)"
                );
                lr.token.expect("self-reacquire returns token")
            }
            o => panic!("expected LockResponse(Acquired), got {o:?}"),
        };
        assert_eq!(token1, token2, "self-reacquire must return the same token");

        // mode.change(Locked) が **broadcast されない** ことを確認する。
        // (= state 変化が無いので broadcast 不要。s1 自身も Locked → Locked への
        //   no-op broadcast を受けない。read_timeout で何も来ないことを検証。)
        //
        // timeout は 500ms に緩めた (旧 100ms)。CI 高負荷時に daemon の
        // broadcast 処理が遅れた場合に false-pass する可能性を減らすため。
        // 待ち時間が増えても、broadcast が来なければ test 全体に与える影響は
        // 500ms 程度。
        s1.set_read_timeout(Some(Duration::from_millis(500)))
            .expect("set read_timeout");
        match Frame::decode_from(&mut s1) {
            Err(_) => {} // 想定通り
            Ok(f) => {
                let m = ControlMessage::decode_from(f.body.as_slice()).expect("decode broadcast");
                panic!("unexpected broadcast on self-reacquire: {m:?}");
            }
        }
        s1.set_read_timeout(None).expect("clear timeout");

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// Mode::Ro client が LockAcquire を送ると mode.not-allowed エラーを返し、
    /// session 全体が Locked 化しない (= session DoS を防ぐ)。
    #[test]
    fn serve_ro_client_lock_acquire_rejected() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        // session 維持用 Rw client (s1)
        let mut s1 = client_connect_with_retry(&sock_path);
        let _r1 = do_client_handshake(&mut s1);
        let _ = Frame::decode_from(&mut s1).expect("s1 leader.notify");

        // Ro client (s2)
        let mut s2 = client_connect_with_retry(&sock_path);
        let req = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|s| s.to_string()).collect(),
            mode: Mode::Ro,
            exclusive: false,
            detach_others: false,
            token: None,
        });
        let body = req.encode_to_vec().expect("encode");
        Frame::cbor_control(body).encode_to(&mut s2).expect("send");
        s2.flush().expect("flush");
        let _ = Frame::decode_from(&mut s2).expect("s2 handshake resp"); // discard
        discard_attach_redraw(&mut s2);

        // s2 (Ro) が LockAcquire 送信 → mode.not-allowed
        Frame::cbor_control(
            ControlMessage::LockAcquire(crate::protocol::messages::LockAcquire {
                wait: false,
                timeout_abs_ms: None,
                timeout_idle_ms: None,
                process_bound: false,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s2)
        .expect("send");
        s2.flush().expect("flush");

        let ef = Frame::decode_from(&mut s2).expect("error response");
        match ControlMessage::decode_from(ef.body.as_slice()).expect("decode") {
            ControlMessage::Error(e) => {
                assert_eq!(e.code, ErrorCode::ModeNotAllowed);
            }
            o => panic!("expected mode.not-allowed Error, got {o:?}"),
        }

        // s1 にも mode.change(Locked) が broadcast されていない (= session DoS が
        // 起きていない) ことを確認する。s1 の read_timeout で何も来ないことを
        // 確認 (Frame::decode が EWOULDBLOCK で error)。
        //
        // timeout は 500ms に緩めた (旧 100ms)。CI 高負荷時に daemon の
        // broadcast 処理が遅れた場合に false-pass する可能性を減らすため。
        s1.set_read_timeout(Some(Duration::from_millis(500)))
            .expect("set read_timeout");
        match Frame::decode_from(&mut s1) {
            Err(_) => {} // 想定通り (= broadcast 来てない)
            Ok(f) => {
                let m = ControlMessage::decode_from(f.body.as_slice()).expect("decode broadcast");
                panic!("unexpected broadcast received on s1: {m:?}");
            }
        }
        s1.set_read_timeout(None).expect("clear timeout");

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s1)
        .expect("send");
        s1.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// slow-loris client (= handshake.request を送らずに socket を開きっぱなし
    /// にする悪意 client) が居ても、他の正規 client は handshake を完了できる。
    ///
    /// 旧実装 (`accept_new_client` を `serve_loop` 内で同期 blocking) ではこの
    /// シナリオで serve_loop 全体が止まり、後続の正規 client は handshake すら
    /// 走らなかった。新実装は handshake worker thread に切り出しているため、
    /// 正規 client は slow-loris と並列に handshake を完了できる。
    #[test]
    fn serve_slow_loris_does_not_block_other_clients() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        // 悪意 client: connect だけして handshake.request は送らない (socket 開きっぱ)。
        let _slow = client_connect_with_retry(&sock_path);

        // 正規 client: 直後に attach → handshake が成功するはず。
        // 旧実装ではここで serve_loop が止まっているので connect は出来ても
        // handshake response が永遠に来ず Frame::decode が EOF / timeout する。
        // 新実装では HANDSHAKE_TIMEOUT (= 5s) 内に response が返る。
        let start = std::time::Instant::now();
        let mut good = client_connect_with_retry(&sock_path);
        // 念のため read timeout を 10s にして「永遠に block」を検知できるようにする
        good.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read_timeout");
        let resp = do_client_handshake(&mut good);
        let elapsed = start.elapsed();
        // 正規 handshake は本来 ms オーダーで終わる。slow-loris の HANDSHAKE_TIMEOUT (= 5s)
        // を待たされていない (= 並列処理されている) ことを確認する。
        assert!(
            elapsed < Duration::from_secs(3),
            "good client handshake took too long ({elapsed:?}), serve_loop may be blocked by slow-loris"
        );
        assert!(resp.leader, "good client (1st rw) should be leader");

        // cleanup
        good.set_read_timeout(None).expect("clear timeout");
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut good)
        .expect("send kill");
        good.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    // ---- DR-0037 段階 1 (C-1): frame の途中で止まる client ----

    /// `s` から frame を 1 つ読み、control message なら decode して返す。
    /// raw_data は body、raw_ack は結果を返す。
    enum Incoming {
        Control(ControlMessage),
        Raw(Vec<u8>),
        Ack(crate::protocol::RawAck),
    }

    fn read_incoming(s: &mut UnixStream, what: &str) -> Incoming {
        let f = Frame::decode_from(s).unwrap_or_else(|e| {
            panic!("{what}: no frame from daemon ({e}); serve loop is likely blocked")
        });
        match f.ty {
            TYPE_CBOR_CONTROL => Incoming::Control(
                ControlMessage::decode_from(f.body.as_slice()).expect("decode control"),
            ),
            TYPE_RAW_DATA => Incoming::Raw(f.body),
            crate::protocol::TYPE_RAW_ACK => Incoming::Ack(
                crate::protocol::RawAck::decode_from(f.body.as_slice()).expect("decode ack"),
            ),
            other => panic!("{what}: unexpected frame type {other}"),
        }
    }

    fn send_control_frame(s: &mut UnixStream, msg: ControlMessage) {
        Frame::cbor_control(msg.encode_to_vec().expect("encode"))
            .encode_to(s)
            .expect("send control");
        s.flush().expect("flush");
    }

    /// status.query を送り、StatusResponse が来るまでの経過時間と response を返す。
    /// 途中の通知 (leader.notify / mode.change) と raw_data は読み飛ばす。
    fn query_status(s: &mut UnixStream) -> (Duration, crate::protocol::messages::StatusResponse) {
        let start = std::time::Instant::now();
        send_control_frame(
            s,
            ControlMessage::StatusQuery(crate::protocol::messages::StatusQuery {}),
        );
        loop {
            if let Incoming::Control(ControlMessage::StatusResponse(sr)) =
                read_incoming(s, "status.query")
            {
                return (start.elapsed(), sr);
            }
        }
    }

    /// raw_data で `input` を送り、ack (ok) と、子の出力中継で `marker` が届くことを
    /// 確かめる。attach 時の redraw も含めて探す。
    fn input_and_expect_relay(s: &mut UnixStream, redraw: &[u8], input: &[u8], marker: &[u8]) {
        Frame::raw_data(input.to_vec())
            .encode_to(s)
            .expect("send raw_data");
        s.flush().expect("flush");
        let mut seen = redraw.to_vec();
        let mut acked = false;
        while !(acked && seen.windows(marker.len()).any(|w| w == marker)) {
            match read_incoming(s, "input relay") {
                Incoming::Ack(a) => {
                    assert_eq!(
                        a.result,
                        crate::protocol::RawAckResult::Ok,
                        "input must be written to the PTY: {a:?}"
                    );
                    acked = true;
                }
                Incoming::Raw(b) => seen.extend(b),
                Incoming::Control(_) => {}
            }
        }
    }

    fn screen_buffer_kind(s: &mut UnixStream) -> crate::protocol::messages::ScreenBufferKind {
        use crate::protocol::messages::{SnapshotComponent, StateSnapshotRequest};
        send_control_frame(
            s,
            ControlMessage::StateSnapshotRequest(StateSnapshotRequest {
                include: vec![SnapshotComponent::Buffer],
                serial: Some(8),
            }),
        );
        loop {
            if let Incoming::Control(ControlMessage::StateSnapshotResponse(resp)) =
                read_incoming(s, "state.snapshot")
            {
                return resp.buffer.expect("buffer requested");
            }
        }
    }

    fn screen_dump_contains(s: &mut UnixStream, marker: &[u8]) {
        use crate::protocol::messages::{
            ScreenDumpFormat as ProtoDumpFormat, ScreenDumpLayer as ProtoDumpLayer,
            ScreenDumpRequest,
        };
        send_control_frame(
            s,
            ControlMessage::ScreenDumpRequest(ScreenDumpRequest {
                format: ProtoDumpFormat::Ansi,
                layer: ProtoDumpLayer::Visible,
                rect: None,
                serial: Some(7),
            }),
        );
        loop {
            if let Incoming::Control(ControlMessage::ScreenDumpResponse(resp)) =
                read_incoming(s, "screen.dump")
            {
                assert!(
                    resp.payload.windows(marker.len()).any(|w| w == marker),
                    "screen dump should contain {:?}",
                    String::from_utf8_lossy(marker)
                );
                return;
            }
        }
    }

    /// DR-0037 テストマトリクス「client が handshake 後に frame の途中で止まる」の 1 セル。
    ///
    /// 先に attach した `stuck` が frame の先頭 `partial` bytes だけ送って止まる。その
    /// 間に別 client (`good`) の status / input / screen dump が応答し、子の出力が中継
    /// され、子が exit すれば daemon が回収して serve を終える。
    ///
    /// 修正前は `stuck` の POLLIN で serve loop が `read_exact` に入って戻らず、`good` の
    /// 読み込みが read timeout で落ちる (= 待ち時間でなく「応答が来ない」ことで失敗する)。
    /// `stuck` を先に attach するのは、serve loop が client を attach 順に処理するため
    /// (= 修正前の実装で確実に `stuck` の read に先に入る)。
    fn assert_serve_responsive_while_peer_stalls_mid_frame(
        cmd: Vec<String>,
        partial: &[u8],
        input: &[u8],
        marker: &[u8],
        exit_input: &[u8],
        expected_exit: i32,
        expected_buffer: crate::protocol::messages::ScreenBufferKind,
    ) {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(cmd);

        let mut stuck = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut stuck);
        let mut good = client_connect_with_retry(&sock_path);
        let (_r, redraw) = do_client_handshake_keep_redraw(&mut good);
        // 応答が来ない場合に test を無限に止めないための上限 (合否は下の 1 秒で見る)。
        good.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");

        stuck.write_all(partial).expect("send partial frame");
        stuck.flush().expect("flush");

        // DR-0037 の受け入れ基準: 別 client の status が 1 秒以内に応答する。
        let (elapsed, sr) = query_status(&mut good);
        assert!(
            elapsed < Duration::from_secs(1),
            "status must answer within 1s while a peer stalls mid-frame, took {elapsed:?}"
        );
        assert_eq!(
            sr.clients.len(),
            2,
            "the stalled client stays attached (its partial frame is not a protocol error)"
        );

        input_and_expect_relay(&mut good, &redraw, input, marker);
        screen_dump_contains(&mut good, marker);
        // 子の category (TUI は alt screen、line-oriented / REPL は primary) の確認。
        assert_eq!(screen_buffer_kind(&mut good), expected_buffer);

        // 子の exit を daemon が回収して serve が返る (stuck は frame の途中のまま)。
        Frame::raw_data(exit_input.to_vec())
            .encode_to(&mut good)
            .expect("send exit input");
        good.flush().expect("flush");
        let exit = join_with_deadline(
            handle,
            Duration::from_secs(10),
            "serve with a client stalled mid-frame",
        )
        .expect("serve");
        assert_eq!(exit, expected_exit);
        drop(stuck);
        drop(good);
    }

    /// cat (line-oriented)。size header の途中 (2 byte) で止まる。実機再現と同じ位置。
    #[test]
    fn serve_stays_responsive_while_peer_stalls_in_size_header_cat() {
        let status = encode_frame(&ControlMessage::StatusQuery(
            crate::protocol::messages::StatusQuery {},
        ));
        assert_serve_responsive_while_peer_stalls_mid_frame(
            vec!["/bin/cat".into()],
            &status[..2],
            b"CAT_MARK\r",
            b"CAT_MARK",
            // 行頭の ^D で cat が EOF を受けて 0 で exit する。
            b"\x04",
            0,
            crate::protocol::messages::ScreenBufferKind::Primary,
        );
    }

    /// bash (interactive REPL)。header が揃い body の途中で止まる。marker は bash が
    /// 評価した結果 (`$((6*7))` → 42) なので、端末 echo でなく子の出力の中継を見る。
    #[test]
    fn serve_stays_responsive_while_peer_stalls_in_body_bash() {
        // 本物の raw_data frame の header (5 byte) + body の一部 (10 / 64 byte)。
        let mut wire = Vec::new();
        Frame::raw_data(vec![b'x'; 64])
            .encode_to(&mut wire)
            .expect("encode");
        assert_serve_responsive_while_peer_stalls_mid_frame(
            vec![
                "/bin/bash".into(),
                "--norc".into(),
                "--noprofile".into(),
                "-i".into(),
            ],
            &wire[..5 + 10],
            b"echo BASH_MARK_$((6*7))\r",
            b"BASH_MARK_42",
            b"exit 7\r",
            7,
            crate::protocol::messages::ScreenBufferKind::Primary,
        );
    }

    /// less (TUI alt screen)。size header (4 byte) だけ揃って type byte の手前で止まる。
    /// 1 画面に収まらない file を表示し、`G` で末尾の marker まで送らせ、`q` で抜ける。
    /// less は CI の runner (ubuntu-latest / macos-latest) の標準 image に含まれる。端末
    /// 種別と利用者の less 設定に左右されないよう、`TERM` と `LESS*` を固定して起動する。
    #[test]
    fn serve_stays_responsive_while_peer_stalls_before_type_byte_less() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pager.txt");
        let mut text: String = (1..=200).map(|i| format!("line {i}\n")).collect();
        text.push_str("LESS_MARK_END\n");
        std::fs::write(&path, text).expect("write pager file");
        let status = encode_frame(&ControlMessage::StatusQuery(
            crate::protocol::messages::StatusQuery {},
        ));
        assert_serve_responsive_while_peer_stalls_mid_frame(
            vec![
                "/usr/bin/env".into(),
                "TERM=xterm-256color".into(),
                "LESS=".into(),
                "LESSOPEN=".into(),
                "LESSCLOSE=".into(),
                "LESSHISTFILE=-".into(),
                "less".into(),
                path.to_string_lossy().into_owned(),
            ],
            &status[..4],
            b"G",
            b"LESS_MARK_END",
            b"q",
            0,
            crate::protocol::messages::ScreenBufferKind::Alternate,
        );
    }

    // ---- DR-0037 段階 4 (C-2, C-6, C-8, C-10): 読まない client と送信 queue ----

    /// 子に出力をさせる手段 (段階 4 のマトリクス用)。
    enum Stimulus<'a> {
        /// raw_data で子の入力に送る (ack は [`read_relay_until`] が確かめる)。
        Input(&'a [u8]),
        /// 子 (`less +F`) が追っている file に追記する。
        Append(&'a std::path::Path, Vec<u8>),
    }

    fn apply_stimulus(s: &mut UnixStream, st: &Stimulus<'_>) {
        match st {
            Stimulus::Input(b) => {
                Frame::raw_data(b.to_vec())
                    .encode_to(s)
                    .expect("send raw_data");
                s.flush().expect("flush");
            }
            Stimulus::Append(path, data) => {
                let f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(path)
                    .expect("open followed file");
                f.write_all(data).expect("append followed file");
            }
        }
    }

    /// 子の出力の中継 (raw_data) に `marker` が現れるまで `s` を読む。`seen` は直前までに
    /// 受け取った bytes (attach の redraw 等)。届いた ack は Ok であることを確かめる。
    /// 戻り値はこの呼び出しで受け取った raw bytes 数。
    fn read_relay_until(s: &mut UnixStream, seen: &[u8], marker: &[u8]) -> usize {
        let mut window = seen.to_vec();
        let mut total = 0usize;
        loop {
            if window.windows(marker.len()).any(|w| w == marker) {
                return total;
            }
            // marker が chunk の境目を跨いでも見つかるよう、末尾 marker.len() - 1 bytes を残す。
            let keep = marker.len().saturating_sub(1).min(window.len());
            window.drain(..window.len() - keep);
            match read_incoming(s, "relay") {
                Incoming::Raw(b) => {
                    total += b.len();
                    window.extend(b);
                }
                Incoming::Ack(a) => assert_eq!(
                    a.result,
                    crate::protocol::RawAckResult::Ok,
                    "input must be written to the PTY: {a:?}"
                ),
                Incoming::Control(_) => {}
            }
        }
    }

    /// 段階 4 のマトリクスの 1 category 分 (子の種類と、出力をさせる手段)。
    struct UnreadCase<'a> {
        cmd: Vec<String>,
        /// 子が刺激を受け付けられる状態になった印 (`less +F` の follow 待ち等)。
        ready_marker: Option<&'a [u8]>,
        /// 大量出力をさせる刺激と、その出力の最後に出る印。
        burst: Stimulus<'a>,
        burst_marker: &'a [u8],
        /// 切断の後に中継が続いていることを見る刺激と印。
        probe: Stimulus<'a>,
        probe_marker: &'a [u8],
        /// 子を終わらせる入力 (順に送る) と exit code。
        exit_inputs: Vec<&'a [u8]>,
        expected_exit: i32,
        expected_buffer: crate::protocol::messages::ScreenBufferKind,
    }

    fn spawn_serve_thread_with_buffer(
        cmd: Vec<String>,
        client_buffer_bytes: usize,
    ) -> (
        std::path::PathBuf,
        TempDir,
        std::thread::JoinHandle<Result<i32, Error>>,
    ) {
        let dir = make_temp_socket_dir();
        let sock_path = dir.path().join("test.sock");
        let mut cfg = DaemonConfig::new("demo", sock_path.clone(), cmd);
        cfg.client_buffer_bytes = client_buffer_bytes;
        let session = Session::start(cfg).expect("start");
        let handle = std::thread::spawn(move || session.serve());
        (sock_path, dir, handle)
    }

    /// `good` を通して子を終わらせ、daemon が回収して serve が返ることを確かめる。
    fn exit_child_and_join(
        good: &mut UnixStream,
        case: &UnreadCase<'_>,
        handle: std::thread::JoinHandle<Result<i32, Error>>,
        what: &str,
    ) {
        for input in &case.exit_inputs {
            Frame::raw_data(input.to_vec())
                .encode_to(good)
                .expect("send exit input");
            good.flush().expect("flush");
        }
        let exit = join_with_deadline(handle, Duration::from_secs(10), what).expect("serve");
        assert_eq!(exit, case.expected_exit);
    }

    /// 切られた client の socket は、daemon が書き終えた分を読み切ると EOF になる
    /// (= 切断が socket の close で完結している)。読み切りを待つ上限は test を無限に
    /// 止めないためのもの。
    fn assert_closed_by_daemon(s: &mut UnixStream, what: &str) -> usize {
        // macOS は相手が既に閉じた socket への SO_RCVTIMEO 設定を EINVAL で断る (= その時は
        // read_to_end がすぐ EOF に着くので上限は要らない)。
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let mut all = Vec::new();
        std::io::Read::read_to_end(s, &mut all)
            .unwrap_or_else(|e| panic!("{what}: daemon must close the socket (got {e})"));
        all.len()
    }

    /// DR-0037 テストマトリクス「client が一切読まない (受信 buffer 満杯)」の 1 セル。
    ///
    /// 先に attach した 3 つの `stuck` は handshake の後に一切読まない。子に大量出力させる
    /// と、`stuck` の socket buffer は埋まり、送信 queue に残りが溜まる (出力は socket
    /// buffer より十分大きい)。その間も別 client (`good`) には子の出力が中継され、status が
    /// 1 秒以内に応答する。`good` が `detach --target=others` で `stuck` を切った直後の
    /// status も 1 秒以内に応答し、中継が続き、子の exit を daemon が回収する。
    ///
    /// 切断の時に読まない client への書き終わりを serve loop が待つ実装 (client ごとに
    /// 500ms) だと、3 client を切る周回で serve loop が約 1.5 秒止まり、切断直後の status が
    /// 1 秒を超える (v0.15.3 で実測 1.51 秒)。
    fn assert_unread_clients_do_not_stall_the_relay(case: UnreadCase<'_>) {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(case.cmd.clone());

        let mut stuck: Vec<UnixStream> = (0..3)
            .map(|_| {
                let mut s = client_connect_with_retry(&sock_path);
                let _ = do_client_handshake(&mut s);
                s
            })
            .collect();
        let mut good = client_connect_with_retry(&sock_path);
        let (_r, redraw) = do_client_handshake_keep_redraw(&mut good);
        // 応答が来ない場合に test を無限に止めないための上限 (合否は下の 1 秒で見る)。
        good.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");

        let mut seen = redraw;
        if let Some(ready) = case.ready_marker {
            read_relay_until(&mut good, &seen, ready);
            seen = Vec::new();
        }
        apply_stimulus(&mut good, &case.burst);
        let relayed = read_relay_until(&mut good, &seen, case.burst_marker);
        assert!(
            relayed >= 512 * 1024,
            "the burst must exceed the socket buffers of the unread clients: {relayed} bytes"
        );

        let (elapsed, sr) = query_status(&mut good);
        assert!(
            elapsed < Duration::from_secs(1),
            "status must answer within 1s while clients do not read, took {elapsed:?}"
        );
        assert_eq!(
            sr.clients.len(),
            4,
            "unread clients under the limit stay attached"
        );

        send_control_frame(
            &mut good,
            ControlMessage::Detach(crate::protocol::messages::Detach {
                target: crate::protocol::messages::DetachTarget::Others,
            }),
        );
        loop {
            if let Incoming::Control(ControlMessage::DetachAck(ack)) =
                read_incoming(&mut good, "detach.ack")
            {
                assert_eq!(ack.dropped_count, 3);
                break;
            }
        }
        let (elapsed, sr) = query_status(&mut good);
        assert!(
            elapsed < Duration::from_secs(1),
            "status must answer within 1s right after dropping unread clients, took {elapsed:?}"
        );
        assert_eq!(sr.clients.len(), 1, "only the requester remains");

        apply_stimulus(&mut good, &case.probe);
        read_relay_until(&mut good, &[], case.probe_marker);
        assert_eq!(screen_buffer_kind(&mut good), case.expected_buffer);

        for (i, s) in stuck.iter_mut().enumerate() {
            assert_closed_by_daemon(s, &format!("stuck client {i}"));
        }
        exit_child_and_join(
            &mut good,
            &case,
            handle,
            "serve after dropping unread clients",
        );
    }

    /// DR-0037 テストマトリクス「client が一切読まない」の backpressure 側の 1 セル。
    ///
    /// 送信 queue の上限 (`client_buffer_bytes`) を小さくし、読まない `stuck` と読む `good` を
    /// attach して子に上限より十分大きい出力をさせる。上限を超えた `stuck` だけが切られ
    /// (socket が close される)、`good` は全部受け取り、status が 1 秒以内に応答する。
    fn assert_only_the_client_over_the_limit_is_cut(case: UnreadCase<'_>) {
        const LIMIT: usize = 256 * 1024;
        let (sock_path, _dir, handle) = spawn_serve_thread_with_buffer(case.cmd.clone(), LIMIT);

        let mut stuck = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut stuck);
        let mut good = client_connect_with_retry(&sock_path);
        let (good_resp, redraw) = do_client_handshake_keep_redraw(&mut good);
        good.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");

        let mut seen = redraw;
        if let Some(ready) = case.ready_marker {
            read_relay_until(&mut good, &seen, ready);
            seen = Vec::new();
        }
        apply_stimulus(&mut good, &case.burst);
        let relayed = read_relay_until(&mut good, &seen, case.burst_marker);

        let (elapsed, sr) = query_status(&mut good);
        assert!(
            elapsed < Duration::from_secs(1),
            "status must answer within 1s after the backpressure cut, took {elapsed:?}"
        );
        let ids: Vec<u64> = sr.clients.iter().map(|c| c.client_id).collect();
        assert_eq!(
            ids,
            vec![good_resp.client_id],
            "only the client over the limit is cut"
        );

        let got = assert_closed_by_daemon(&mut stuck, "client over the limit");
        assert!(
            got < relayed,
            "the cut client must not have received the whole burst ({got} of {relayed} bytes)"
        );

        apply_stimulus(&mut good, &case.probe);
        read_relay_until(&mut good, &[], case.probe_marker);
        exit_child_and_join(&mut good, &case, handle, "serve after a backpressure cut");
    }

    /// cat (line-oriented)。`cat - BIG -` は最初の `-` (端末) の EOF (行頭の ^D) で BIG を
    /// 出し、2 つ目の `-` で端末を読み続ける (端末の EOF は後続の read に残らない)。
    fn cat_unread_case(dir: &std::path::Path, burst_lines: usize) -> UnreadCase<'static> {
        let big = dir.join("big.txt");
        let mut text: String = (0..burst_lines)
            .map(|i| format!("cat burst line {i:07} abcdefghijklmnopqrstuvwxyz\n"))
            .collect();
        text.push_str("CAT_BURST_END\n");
        std::fs::write(&big, text).expect("write burst file");
        UnreadCase {
            cmd: vec![
                "/bin/cat".into(),
                "-".into(),
                big.to_string_lossy().into_owned(),
                "-".into(),
            ],
            ready_marker: None,
            burst: Stimulus::Input(b"\x04"),
            burst_marker: b"CAT_BURST_END",
            probe: Stimulus::Input(b"CAT_PROBE\r"),
            probe_marker: b"CAT_PROBE",
            exit_inputs: vec![b"\x04"],
            expected_exit: 0,
            expected_buffer: crate::protocol::messages::ScreenBufferKind::Primary,
        }
    }

    /// bash (interactive REPL)。marker は bash が評価した結果 (`$((6*7))` → 42) なので、
    /// 端末 echo でなく子の出力の中継を見る。
    fn bash_unread_case(burst: &'static [u8]) -> UnreadCase<'static> {
        UnreadCase {
            cmd: vec![
                "/bin/bash".into(),
                "--norc".into(),
                "--noprofile".into(),
                "-i".into(),
            ],
            ready_marker: None,
            burst: Stimulus::Input(burst),
            burst_marker: b"BASH_BURST_42",
            probe: Stimulus::Input(b"echo BASH_PROBE_$((6*7))\r"),
            probe_marker: b"BASH_PROBE_42",
            exit_inputs: vec![b"exit 7\r"],
            expected_exit: 7,
            expected_buffer: crate::protocol::messages::ScreenBufferKind::Primary,
        }
    }

    /// less (TUI alt screen)。`less +F` は追っている file に追記された行を全部描く
    /// (= TUI が大量に描画する場面)。^C で follow を抜け、`q` で終わる。端末種別と利用者の
    /// less 設定に左右されないよう、`TERM` と `LESS*` を固定して起動する。
    fn less_unread_case(path: &std::path::Path, burst_lines: usize) -> UnreadCase<'_> {
        std::fs::write(path, "less first line\n").expect("write followed file");
        let mut burst: Vec<u8> = (0..burst_lines)
            .flat_map(|i| {
                format!("less burst line {i:07} abcdefghijklmnopqrstuvwxyz\n").into_bytes()
            })
            .collect();
        burst.extend_from_slice(b"LESS_BURST_END\n");
        UnreadCase {
            cmd: vec![
                "/usr/bin/env".into(),
                "TERM=xterm-256color".into(),
                "LESS=".into(),
                "LESSOPEN=".into(),
                "LESSCLOSE=".into(),
                "LESSHISTFILE=-".into(),
                "less".into(),
                "+F".into(),
                path.to_string_lossy().into_owned(),
            ],
            ready_marker: Some(b"Waiting for data"),
            burst: Stimulus::Append(path, burst),
            burst_marker: b"LESS_BURST_END",
            probe: Stimulus::Append(path, b"LESS_PROBE_LINE\n".to_vec()),
            probe_marker: b"LESS_PROBE_LINE",
            exit_inputs: vec![b"\x03", b"q"],
            expected_exit: 0,
            expected_buffer: crate::protocol::messages::ScreenBufferKind::Alternate,
        }
    }

    /// 約 1 MB (= 20000 行 × 約 50 bytes)。
    const UNREAD_BURST_LINES: usize = 20_000;
    /// 約 2 MB。上限 (256 KiB) + socket buffer (Linux の既定で約 200 KiB) を十分超える。
    const OVER_LIMIT_BURST_LINES: usize = 40_000;

    #[test]
    fn serve_keeps_relaying_while_clients_do_not_read_cat() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_unread_clients_do_not_stall_the_relay(cat_unread_case(
            dir.path(),
            UNREAD_BURST_LINES,
        ));
    }

    #[test]
    fn serve_keeps_relaying_while_clients_do_not_read_bash() {
        assert_unread_clients_do_not_stall_the_relay(bash_unread_case(
            b"head -c 1000000 /dev/zero | tr '\\0' y; echo; echo BASH_BURST_$((6*7))\r",
        ));
    }

    #[test]
    fn serve_keeps_relaying_while_clients_do_not_read_less() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("follow.txt");
        assert_unread_clients_do_not_stall_the_relay(less_unread_case(&path, UNREAD_BURST_LINES));
    }

    #[test]
    fn serve_cuts_only_the_client_over_the_limit_cat() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_only_the_client_over_the_limit_is_cut(cat_unread_case(
            dir.path(),
            OVER_LIMIT_BURST_LINES,
        ));
    }

    #[test]
    fn serve_cuts_only_the_client_over_the_limit_bash() {
        assert_only_the_client_over_the_limit_is_cut(bash_unread_case(
            b"head -c 2000000 /dev/zero | tr '\\0' y; echo; echo BASH_BURST_$((6*7))\r",
        ));
    }

    #[test]
    fn serve_cuts_only_the_client_over_the_limit_less() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("follow.txt");
        assert_only_the_client_over_the_limit_is_cut(less_unread_case(
            &path,
            OVER_LIMIT_BURST_LINES,
        ));
    }

    /// serve_loop を 1 回だけ回す helper。`Session::serve` を通さないので、upgrade の要求で
    /// serve_loop が返っても self-exec しない。返った後は attach 中の client と closing を drop
    /// する (= exec で client の socket が閉じるのと同じ)。戻り値は outcome の Debug 表記。
    fn spawn_serve_loop_once(
        cmd: Vec<String>,
    ) -> (std::path::PathBuf, TempDir, std::thread::JoinHandle<String>) {
        let dir = make_temp_socket_dir();
        let sock_path = dir.path().join("test.sock");
        let cfg = DaemonConfig::new("demo", sock_path.clone(), cmd);
        let handle = std::thread::spawn(move || {
            let session = Session::start(cfg).expect("start");
            let inner = session.inner.as_ref().expect("session inner");
            let config = &session.config;
            let mut clients: Vec<ClientHandle> = Vec::new();
            let mut closing: Vec<ClosingClient> = Vec::new();
            let mut next_client_id = 0u64;
            let mut state = SessionState::default();
            let mut scrollback = Scrollback::new(config.scrollback_bytes);
            let mut screen_state = ScreenState::new(config.rows, config.cols, 100);
            let mut pending_redraws = Vec::new();
            let outcome = serve_loop(
                &inner.pty,
                inner.child,
                &inner.listener,
                &mut clients,
                &mut closing,
                &mut next_client_id,
                config,
                &mut state,
                &mut scrollback,
                &mut screen_state,
                &mut pending_redraws,
                None,
                None,
            );
            drop(clients);
            drop(closing);
            format!("{outcome:?}")
            // session の drop が子を畳む
        });
        (sock_path, dir, handle)
    }

    /// 読み終えた bytes を frame 列に分け、raw_data の body を連結したものと control message の
    /// 列を返す (末尾の途中までの frame は捨てる)。
    fn split_frames(bytes: &[u8]) -> (Vec<u8>, Vec<ControlMessage>) {
        let mut cur = std::io::Cursor::new(bytes);
        let mut raw = Vec::new();
        let mut controls = Vec::new();
        while let Ok(f) = Frame::decode_from(&mut cur) {
            match f.ty {
                TYPE_RAW_DATA => raw.extend(f.body),
                TYPE_CBOR_CONTROL => {
                    if let Ok(m) = ControlMessage::decode_from(f.body.as_slice()) {
                        controls.push(m);
                    }
                }
                _ => {}
            }
        }
        (raw, controls)
    }

    /// DR-0028 §4 / DR-0037 段階 4: `detach --target=all` で closing に移った client の送信
    /// queue (読まずに溜めた子の出力 + detach.ack) も、upgrade の self-exec の前に送り切る。
    ///
    /// `x` は子の約 1 MB の出力を読まずに溜めてから `detach --target=all` を送る (x 自身も
    /// closing に移り、queue の末尾に detach.ack が積まれる)。detach が処理されたことは、同じく
    /// 切られた `u` の EOF で見る。続けて新しい client `c` が upgrade
    /// を要求し、c が upgrade.ack を受け取ってから x が読み始める。serve_loop が返った後に
    /// socket を閉じても、x には溜めた出力の最後と detach.ack が届いている。
    /// closing を見ずに attach 中の client だけで送り切りを判定すると、c の ack を書いた時点で
    /// 返り、x の queue は捨てられる。
    #[test]
    fn upgrade_delivers_the_queue_of_clients_closing_after_detach_all() {
        let files = tempfile::tempdir().expect("tempdir");
        let big = files.path().join("big.txt");
        let mut text: String = (0..UNREAD_BURST_LINES)
            .map(|i| format!("cat burst line {i:07} abcdefghijklmnopqrstuvwxyz\n"))
            .collect();
        text.push_str("CAT_BURST_END\n");
        std::fs::write(&big, text).expect("write burst file");
        let (sock_path, _dir, handle) = spawn_serve_loop_once(vec![
            "/bin/cat".into(),
            "-".into(),
            big.to_string_lossy().into_owned(),
            "-".into(),
        ]);

        let mut x = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut x);
        let mut u = client_connect_with_retry(&sock_path);
        let (_r, redraw) = do_client_handshake_keep_redraw(&mut u);
        u.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");
        apply_stimulus(&mut u, &Stimulus::Input(b"\x04"));
        read_relay_until(&mut u, &redraw, b"CAT_BURST_END");

        send_control_frame(
            &mut x,
            ControlMessage::Detach(crate::protocol::messages::Detach {
                target: crate::protocol::messages::DetachTarget::All,
            }),
        );
        // detach.ack は要求元 (x) にだけ積まれる。u は切られて EOF を見る (= detach が処理された)。
        while Frame::decode_from(&mut u).is_ok() {}

        let mut c = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut c);
        c.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");
        send_control_frame(
            &mut c,
            ControlMessage::UpgradeRequest(crate::protocol::messages::UpgradeRequest {
                binary_path: None,
            }),
        );
        loop {
            if let Incoming::Control(ControlMessage::UpgradeAck(_)) =
                read_incoming(&mut c, "upgrade.ack")
            {
                break;
            }
        }

        let x_reader = std::thread::spawn(move || {
            let _ = x.set_read_timeout(Some(Duration::from_secs(10)));
            let mut all = Vec::new();
            let _ = std::io::Read::read_to_end(&mut x, &mut all);
            all
        });
        let outcome = join_with_deadline(handle, Duration::from_secs(10), "serve_loop upgrade");
        assert_eq!(outcome, "UpgradeRequested");
        let got = join_with_deadline(x_reader, Duration::from_secs(15), "closing reader");
        let (raw, controls) = split_frames(&got);
        assert!(
            raw.windows(13).any(|w| w == b"CAT_BURST_END"),
            "the closing client's backlog must be delivered before the exec ({} bytes)",
            got.len()
        );
        assert!(
            controls
                .iter()
                .any(|m| matches!(m, ControlMessage::DetachAck(_))),
            "detach.ack queued to the closing client must be delivered before the exec"
        );
    }

    /// DR-0028 Phase 1 の隠し trigger (SIGUSR1) も、upgrade.request と同じ upgrade 待ちの state を
    /// 立てる (= serve_loop が client に積んだ frame を書き終えてから UpgradeRequested を返す)。
    /// SIGUSR1 を受けて即座に UpgradeRequested を返すと、送り切りを通らずに self-exec する。
    #[test]
    fn sigusr1_enters_the_same_upgrade_wait_as_upgrade_request() {
        let state = SessionState::default();
        let lifecycle = ChildLifecycle::default();
        let config = DaemonConfig::new(
            "t",
            std::path::PathBuf::from("/tmp/t.sock"),
            vec!["cmd".into()],
        );
        let outcome = handle_suspend_signals(
            &[Signal::SIGUSR1 as i32 as u8],
            Pid::from_raw(1),
            &config,
            &lifecycle,
            &state,
        );
        assert!(
            outcome.is_none(),
            "SIGUSR1 must not return UpgradeRequested directly (it would skip the flush)"
        );
        assert!(state.is_upgrade_pending());
    }

    /// daemon が SIGCONT を受けた時の「子が止まっていれば起こす」確認は、子の終了の報告を
    /// 消費しない。SIGCONT の処理と子の終了が重なった時 (= 確認の時点で子が既に終わっていて
    /// zombie になっている) に終了の報告を取ってしまうと、serve_loop の後段の
    /// `waitpid` は ECHILD になり、子が生きている扱いのまま master の EOF を 5ms ごとに
    /// 読み続けて daemon が終わらない (= 子の exit code も失う)。SIGCONT は外から daemon に
    /// 送れる (`kill -CONT <daemon-pid>`) ので、子の終了と重なりうる。
    ///
    /// 終わった子 (zombie) を用意して SIGCONT を処理させ、その後も子の終了を `waitpid`
    /// で回収できることを見る。
    #[test]
    fn sigcont_check_does_not_consume_the_exit_of_a_finished_child() {
        let mut spawned = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn true");
        let child = Pid::from_raw(spawned.id() as i32);
        // 子が終わって zombie になるまで待つ (報告は消費しない)。
        crate::sys::procstate::wait_exit_nowait(child.as_raw()).expect("waitid");

        let state = SessionState::default();
        let lifecycle = ChildLifecycle::default();
        let config = DaemonConfig::new(
            "t",
            std::path::PathBuf::from("/tmp/t.sock"),
            vec!["cmd".into()],
        );
        let outcome = handle_suspend_signals(
            &[Signal::SIGCONT as i32 as u8],
            child,
            &config,
            &lifecycle,
            &state,
        );
        assert!(outcome.is_none());
        assert_eq!(
            waitpid(child, Some(WaitPidFlag::WNOHANG)),
            Ok(WaitStatus::Exited(child, 0)),
            "SIGCONT の確認が子の終了の報告を消費した"
        );
        // std の Child にも回収済みを伝える必要は無い (wait は ECHILD を無視して終わる)。
        let _ = spawned.try_wait();
    }

    /// 上の対: SIGCONT の確認は、止まっていてまだ latch に載っていない子 (= 停止の報告が
    /// wait queue に残っている) を見つけて起こす (「daemon が止まっている間に子が止まり、
    /// daemon に CONT が来た」順序で SIGCHLD と SIGCONT が同じ drain に入るケース)。報告は
    /// 覗くだけなので、後段の `waitpid(WUNTRACED)` も停止を観測できる。
    #[test]
    fn sigcont_check_wakes_a_stopped_child_not_yet_latched() {
        let mut spawned = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let child = Pid::from_raw(spawned.id() as i32);
        nix::sys::signal::kill(child, Signal::SIGSTOP).expect("SIGSTOP");
        assert_eq!(
            crate::sys::procstate::wait_stopped_nowait(child.as_raw()).expect("waitid"),
            libc::CLD_STOPPED
        );

        let state = SessionState::default();
        let lifecycle = ChildLifecycle::default();
        let config = DaemonConfig::new(
            "t",
            std::path::PathBuf::from("/tmp/t.sock"),
            vec!["cmd".into()],
        );
        assert!(!lifecycle.is_stopped(), "前提: latch はまだ立っていない");
        let outcome = handle_suspend_signals(
            &[Signal::SIGCONT as i32 as u8],
            child,
            &config,
            &lifecycle,
            &state,
        );
        assert!(outcome.is_none());

        // 起こされたことを kernel の process state で見る (SIGCONT の反映を待つ上限は 5 秒)。
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::sys::procstate::is_stopped(child.as_raw()) != Some(false) {
            assert!(
                Instant::now() < deadline,
                "SIGCONT の確認が止まった子を起こさなかった"
            );
            std::thread::yield_now();
        }
        let _ = spawned.kill();
        let _ = spawned.wait();
    }

    /// handshake の応答と attach の最初の redraw は 1 組: redraw が `client_buffer_bytes` より
    /// 大きくても、新しい client は attach できる (応答を積んだ後の queue に上限の判定をすると、
    /// 新しい client が attach 直後に overflow で切られる)。
    #[test]
    fn attach_succeeds_when_the_redraw_is_larger_than_the_client_buffer() {
        const LIMIT: usize = 512;
        let files = tempfile::tempdir().expect("tempdir");
        let text_path = files.path().join("screen.txt");
        let mut text: String = (0..30)
            .map(|i| format!("redraw line {i:02} abcdefghijklmnopqrstuvwxyz0123456789\n"))
            .collect();
        text.push_str("REDRAW_READY\n");
        std::fs::write(&text_path, text).expect("write screen file");
        // `cat - FILE -`: 最初の client が attach してから (行頭の ^D で) 画面を埋めさせる。
        let (sock_path, _dir, handle) = spawn_serve_thread_with_buffer(
            vec![
                "/bin/cat".into(),
                "-".into(),
                text_path.to_string_lossy().into_owned(),
                "-".into(),
            ],
            LIMIT,
        );

        let mut first = client_connect_with_retry(&sock_path);
        let (first_resp, redraw) = do_client_handshake_keep_redraw(&mut first);
        first
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");
        apply_stimulus(&mut first, &Stimulus::Input(b"\x04"));
        read_relay_until(&mut first, &redraw, b"REDRAW_READY");

        let mut late = client_connect_with_retry(&sock_path);
        let (late_resp, late_redraw) = do_client_handshake_keep_redraw(&mut late);
        assert!(
            late_redraw.len() > LIMIT,
            "precondition: the redraw ({} bytes) exceeds client_buffer_bytes",
            late_redraw.len()
        );
        assert!(late_redraw.windows(12).any(|w| w == b"REDRAW_READY"));
        late.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");
        let (_elapsed, sr) = query_status(&mut late);
        let ids: Vec<u64> = sr.clients.iter().map(|c| c.client_id).collect();
        assert!(
            ids.contains(&first_resp.client_id) && ids.contains(&late_resp.client_id),
            "both clients stay attached: {ids:?}"
        );

        apply_stimulus(&mut late, &Stimulus::Input(b"\x04"));
        let exit = join_with_deadline(handle, Duration::from_secs(10), "serve").expect("serve");
        assert_eq!(exit, 0);
    }

    fn encode_frame(msg: &ControlMessage) -> Vec<u8> {
        let mut wire = Vec::new();
        Frame::cbor_control(msg.encode_to_vec().expect("encode"))
            .encode_to(&mut wire)
            .expect("encode frame");
        wire
    }

    /// 途中で止まっていた frame は、残りが届けば 1 frame として処理される (= 受信途中の
    /// bytes を捨てたり、届いた分だけで解釈したりしない)。別 client の操作を挟んで、
    /// frame を 3 回に分けて届ける。
    #[test]
    fn serve_completes_frame_delivered_in_pieces_across_iterations() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut slow = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut slow);
        let mut good = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut good);
        for s in [&mut slow, &mut good] {
            s.set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set read timeout");
        }

        let status = encode_frame(&ControlMessage::StatusQuery(
            crate::protocol::messages::StatusQuery {},
        ));
        // header の途中 / body の途中 / 残り、の 3 分割。
        let cuts = [2, 7, status.len()];
        let mut prev = 0;
        for (k, &cut) in cuts.iter().enumerate() {
            slow.write_all(&status[prev..cut]).expect("send piece");
            slow.flush().expect("flush");
            prev = cut;
            if k + 1 < cuts.len() {
                // 途中の間も daemon は別 client に応答している。
                let (_, sr) = query_status(&mut good);
                assert_eq!(sr.clients.len(), 2);
            }
        }
        // 最後の piece で揃った status.query に slow 自身が応答を受け取る。
        loop {
            if let Incoming::Control(ControlMessage::StatusResponse(sr)) =
                read_incoming(&mut slow, "slow status.query")
            {
                assert_eq!(sr.clients.len(), 2);
                break;
            }
        }

        send_control_frame(
            &mut good,
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            }),
        );
        let _ = join_with_deadline(handle, Duration::from_secs(10), "serve after kill");
    }

    /// `n` 個の status.query を 1 回の write で送り、`n` 個の StatusResponse を受け取る。
    fn burst_status_queries(s: &mut UnixStream, n: usize, close_after: bool) {
        let status = encode_frame(&ControlMessage::StatusQuery(
            crate::protocol::messages::StatusQuery {},
        ));
        let wire: Vec<u8> = std::iter::repeat_n(status, n).flatten().collect();
        s.write_all(&wire).expect("send burst");
        s.flush().expect("flush");
        if close_after {
            s.shutdown(std::net::Shutdown::Write)
                .expect("shutdown write");
        }
        let mut responses = 0;
        while responses < n {
            if let Incoming::Control(ControlMessage::StatusResponse(_)) =
                read_incoming(s, "burst status.query")
            {
                responses += 1;
            }
        }
    }

    /// 1 回の write (= daemon 側では 1 回の recv) に複数 frame が入っても、全部処理
    /// される。2 つ目以降は socket から読み出し済みで POLLIN が立たないため、decoder に
    /// 残った frame を poll で待たずに処理する経路の検証 (子は無出力の sleep なので、
    /// 他のイベントで loop が起きることはない)。続けて、送信直後に送信側を閉じても close
    /// より前の frame は全部処理されてから切断される。
    #[test]
    fn serve_processes_every_frame_of_a_single_write() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut killer = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut killer);
        let mut burst = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut burst);
        burst
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");

        burst_status_queries(&mut burst, 3, false);
        burst_status_queries(&mut burst, 2, true);

        send_control_frame(
            &mut killer,
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            }),
        );
        let _ = join_with_deadline(handle, Duration::from_secs(10), "serve after kill");
    }

    /// 1 つの client が小さな frame を送り続けている最中 (= decoder に揃った frame が
    /// 常に残り、poll を待たない周回が続く) でも、新しい client の handshake が取り込ま
    /// れ、その client の status が 1 秒以内に応答する。
    ///
    /// 観測: 「その間も flood の frame が処理されている」は、flood が受け取る
    /// StatusResponse の client 一覧で数える。新 client は status.query と detach を 1 回の
    /// write で送るので、daemon は新 client の登録から「status に応答した次の周回」まで
    /// その client を一覧に載せる。一覧に新 client が載った flood への応答の数 = その間に
    /// daemon が処理した flood の frame の数になる (daemon 側の順序なので、test 側の
    /// reader thread がいつ読むかに左右されない。1 core では新 client の往復の間に reader
    /// thread が走らないことがある)。
    #[test]
    fn serve_admits_new_client_while_peer_floods_tiny_frames() {
        use crate::protocol::messages::{Detach, DetachTarget, StatusQuery};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut flood = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut flood);
        let mut flood_rx = flood.try_clone().expect("clone flood");

        // flood への応答を読み続ける (読まないと backpressure で切られる)。応答ごとに
        // client 一覧に載った client id を数え、接続が閉じたら返す。最初の応答で
        // 「flood の処理が始まった」ことを通知する。
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let reader = std::thread::spawn(move || {
            let mut listed: std::collections::HashMap<u64, usize> =
                std::collections::HashMap::new();
            let mut answered = 0usize;
            while let Ok(f) = Frame::decode_from(&mut flood_rx) {
                if f.ty != TYPE_CBOR_CONTROL {
                    continue;
                }
                if let Ok(ControlMessage::StatusResponse(sr)) =
                    ControlMessage::decode_from(f.body.as_slice())
                {
                    for c in &sr.clients {
                        *listed.entry(c.client_id).or_default() += 1;
                    }
                    answered += 1;
                    if answered == 1 {
                        let _ = started_tx.send(());
                    }
                }
            }
            listed
        });
        // 約 64KiB 分の最小級 frame を 1 回の write で送り続ける (= daemon の 1 回の recv に
        // 数千 frame 入る)。止めるまで送る。
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let stop = Arc::clone(&stop);
            let status = encode_frame(&ControlMessage::StatusQuery(
                crate::protocol::messages::StatusQuery {},
            ));
            let chunk: Vec<u8> = std::iter::repeat_n(status.as_slice(), 64 * 1024 / status.len())
                .flatten()
                .copied()
                .collect();
            std::thread::spawn(move || {
                let mut chunks = 0usize;
                while !stop.load(Ordering::SeqCst) {
                    if flood.write_all(&chunk).is_err() {
                        break;
                    }
                    chunks += 1;
                }
                chunks
            })
        };
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("flood must start being answered");

        let mut newcomer = client_connect_with_retry(&sock_path);
        newcomer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let resp = do_client_handshake(&mut newcomer);
        assert!(!resp.leader, "flood client is the leader");
        let wire: Vec<u8> = [
            encode_frame(&ControlMessage::StatusQuery(StatusQuery {})),
            encode_frame(&ControlMessage::Detach(Detach {
                target: DetachTarget::Myself,
            })),
        ]
        .concat();
        let sent = std::time::Instant::now();
        newcomer.write_all(&wire).expect("send status + detach");
        let sr = loop {
            if let Incoming::Control(ControlMessage::StatusResponse(sr)) =
                read_incoming(&mut newcomer, "status.query")
            {
                break sr;
            }
        };
        let elapsed = sent.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "status must answer within 1s while a peer floods, took {elapsed:?}"
        );
        assert_eq!(sr.clients.len(), 2);
        assert!(
            !writer.is_finished(),
            "flood must still be in progress during the newcomer's handshake"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = join_with_deadline(writer, Duration::from_secs(10), "flood writer");
        let mut killer = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut killer);
        send_control_frame(
            &mut killer,
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            }),
        );
        let _ = join_with_deadline(handle, Duration::from_secs(10), "serve after kill");
        let listed = join_with_deadline(reader, Duration::from_secs(10), "flood reader");
        let meanwhile = listed.get(&resp.client_id).copied().unwrap_or(0);
        assert!(
            meanwhile > 0,
            "flood frames were being processed while the newcomer was attached \
             ({meanwhile} flood responses listed the newcomer)"
        );
    }

    /// decoder に揃った frame を poll を待たずに処理している最中 (= socket は空で、poll(0)
    /// が Timeout を返す周回が続く) に、新しい client の handshake が取り込まれる。
    ///
    /// 観測: burst 側を `RwNoLeader` で attach し、新 client (Rw) を leader にする。新 client
    /// の登録時に daemon が burst 側へ `leader.notify` を broadcast するので、burst 側の
    /// 受信列で `leader.notify` の前に届いた ack の数 = 登録時点で処理済みだった burst frame
    /// の数になる (daemon 側の順序なので、test 側の読み遅れに左右されない)。それが burst
    /// 全体より少なければ、burst の処理中に登録された。
    #[test]
    fn serve_admits_new_client_while_buffered_frames_drain() {
        use crate::protocol::messages::LeaderNotify;

        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut burst = client_connect_with_retry(&sock_path);
        let _ = handshake_as(&mut burst, Mode::RwNoLeader);
        // burst 全体が 1 回の write で kernel に載り、daemon の 1 回の recv (64KiB) に
        // まとめて入るように送信 buffer を広げる。
        nix::sys::socket::setsockopt(&burst, nix::sys::socket::sockopt::SndBuf, &(512 * 1024))
            .expect("SO_SNDBUF");
        let mut burst_rx = burst.try_clone().expect("clone burst");

        // 空の raw_data frame (5 byte) を 64KiB に収まるだけ。
        let mut empty = Vec::new();
        Frame::raw_data(Vec::new())
            .encode_to(&mut empty)
            .expect("encode");
        let total = CLIENT_RECV_CHUNK / empty.len();
        let wire: Vec<u8> = std::iter::repeat_n(empty.as_slice(), total)
            .flatten()
            .copied()
            .collect();

        // burst 側の受信: ack を数え、leader.notify の時点の ack 数を記録する。
        let (first_ack_tx, first_ack_rx) = std::sync::mpsc::channel::<()>();
        let reader = std::thread::spawn(move || {
            let mut acks = 0usize;
            let mut acks_before_notify = None;
            while acks < total {
                let Ok(f) = Frame::decode_from(&mut burst_rx) else {
                    break;
                };
                if f.ty == crate::protocol::TYPE_RAW_ACK {
                    acks += 1;
                    if acks == 1 {
                        let _ = first_ack_tx.send(());
                    }
                } else if f.ty == TYPE_CBOR_CONTROL
                    && matches!(
                        ControlMessage::decode_from(f.body.as_slice()),
                        Ok(ControlMessage::LeaderNotify(LeaderNotify {
                            client_id: Some(_)
                        }))
                    )
                {
                    acks_before_notify.get_or_insert(acks);
                }
            }
            (acks, acks_before_notify)
        });

        burst.write_all(&wire).expect("send burst");
        burst.flush().expect("flush");
        first_ack_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("burst must start being processed");

        let mut newcomer = client_connect_with_retry(&sock_path);
        newcomer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let resp = handshake_as(&mut newcomer, Mode::Rw);
        assert!(resp.leader, "newcomer becomes the leader");

        let (acks, acks_before_notify) =
            join_with_deadline(reader, Duration::from_secs(10), "burst reader");
        assert_eq!(acks, total, "every burst frame is processed");
        // leader.notify が burst の全 ack より後なら None (= 処理し終えてから登録された)。
        let k = acks_before_notify.unwrap_or(total);
        assert!(
            k < total,
            "newcomer must be admitted while the burst drains (admitted after {k}/{total})"
        );

        send_control_frame(
            &mut newcomer,
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            }),
        );
        let _ = join_with_deadline(handle, Duration::from_secs(10), "serve after kill");
        drop(burst);
    }

    /// decoder に揃った frame を poll(0) の Timeout 周回で処理している間も、Timeout 時の
    /// 子の状態確認 (stopped 中の復帰確認) が走る。
    ///
    /// macOS は子の continue で SIGCHLD を送らないので、stopped の latch を下ろす契機は
    /// Timeout 周回の確認だけになる。burst (空 raw_data の列 + 末尾の status.query) の
    /// 処理が始まってから子を SIGCONT し、burst 末尾の status が running を返すことを見る。
    /// 末尾の status は burst の残りと同じ decoder 内にあり、通常の Timeout 周回を挟まずに
    /// 処理されるため、burst 処理中に確認が走っていなければ stopped のまま返る (Linux は
    /// continue でも SIGCHLD が来るので、この test は macOS でだけ差を検出する)。
    #[test]
    fn serve_observes_child_resume_while_buffered_frames_drain() {
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut ctl = client_connect_with_retry(&sock_path);
        let _ = do_client_handshake(&mut ctl);
        ctl.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let (_, sr) = query_status(&mut ctl);
        let child = Pid::from_raw(sr.child_pid.expect("child alive") as i32);

        nix::sys::signal::kill(child, Signal::SIGSTOP).expect("SIGSTOP");
        assert_child_stopped(child);
        // daemon が stopped を観測すると leader に通知が来る。status を連続で問い合わせて
        // 待つと poll が毎周 Ready になり、self-pipe を持たない serve (同一 process で別の
        // serve が self-pipe を持つ test 並走時) の Timeout 周回の確認が走らなくなるので、
        // 通知を待つ。
        loop {
            if let Incoming::Control(ControlMessage::SessionChildStoppedNotify(_)) =
                read_incoming(&mut ctl, "session.child-stopped notify")
            {
                break;
            }
        }
        assert!(query_status(&mut ctl).1.child_stopped);

        let mut burst = client_connect_with_retry(&sock_path);
        let _ = handshake_as(&mut burst, Mode::RwNoLeader);
        nix::sys::socket::setsockopt(&burst, nix::sys::socket::sockopt::SndBuf, &(512 * 1024))
            .expect("SO_SNDBUF");
        let mut burst_rx = burst.try_clone().expect("clone burst");
        let status = encode_frame(&ControlMessage::StatusQuery(
            crate::protocol::messages::StatusQuery {},
        ));
        let mut empty = Vec::new();
        Frame::raw_data(Vec::new())
            .encode_to(&mut empty)
            .expect("encode");
        let n = (CLIENT_RECV_CHUNK - status.len()) / empty.len();
        let mut wire: Vec<u8> = std::iter::repeat_n(empty.as_slice(), n)
            .flatten()
            .copied()
            .collect();
        wire.extend_from_slice(&status);

        let (first_ack_tx, first_ack_rx) = std::sync::mpsc::channel::<()>();
        let reader = std::thread::spawn(move || {
            let mut acks = 0usize;
            loop {
                let f = Frame::decode_from(&mut burst_rx).expect("burst frame");
                if f.ty == crate::protocol::TYPE_RAW_ACK {
                    acks += 1;
                    if acks == 1 {
                        let _ = first_ack_tx.send(());
                    }
                } else if f.ty == TYPE_CBOR_CONTROL
                    && let Ok(ControlMessage::StatusResponse(sr)) =
                        ControlMessage::decode_from(f.body.as_slice())
                {
                    return (acks, sr);
                }
            }
        });

        burst.write_all(&wire).expect("send burst");
        burst.flush().expect("flush");
        first_ack_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("burst must start being processed");
        nix::sys::signal::kill(child, Signal::SIGCONT).expect("SIGCONT");

        let (acks, sr) = join_with_deadline(reader, Duration::from_secs(10), "burst reader");
        assert_eq!(acks, n, "status.query is the last frame of the burst");
        assert!(
            !sr.child_stopped,
            "the resumed child must be observed while the burst drains"
        );

        send_control_frame(
            &mut ctl,
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            }),
        );
        let _ = join_with_deadline(handle, Duration::from_secs(10), "serve after kill");
        drop(burst);
    }

    /// `mode` で handshake し、attach 復元の redraw frame を読み捨てて response を返す。
    fn handshake_as(stream: &mut UnixStream, mode: Mode) -> HandshakeResponse {
        let req = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|s| s.to_string()).collect(),
            mode,
            exclusive: false,
            detach_others: false,
            token: None,
        });
        send_control_frame(stream, req);
        let resp_frame = Frame::decode_from(stream).expect("decode response");
        let resp =
            match ControlMessage::decode_from(resp_frame.body.as_slice()).expect("decode cbor") {
                ControlMessage::HandshakeResponse(r) => r,
                other => panic!("unexpected: {other:?}"),
            };
        discard_attach_redraw(stream);
        resp
    }

    /// `MAX_PENDING_HANDSHAKES` と `MAX_CLIENTS_PER_DAEMON` は **独立 cap**
    /// であり、attached client が attach 上限に達していても新規 handshake は
    /// `MAX_PENDING_HANDSHAKES` 個まで受け付けられる (= pending 段階の枠は別管理)。
    ///
    /// 旧実装は `clients + pending >= MAX_PENDING_HANDSHAKES (= 64)` の合算条件で
    /// reject していたため、attach 数が上限に達した瞬間に **新規 attach も
    /// handshake も両方無音 reject** になる事故があった。本テストは:
    /// - attached client が複数居る状態で、新規 connection が即 close されない
    ///   (= accept は成功する → handshake worker は spawn される)
    /// - これが小さい client 数でも再現できる (= 上限合算 ≠ 上限独立 を区別する)
    ///
    /// 実機で 64 client × handshake 完了を 1 test で再現するのは fd resource を
    /// 大量消費するため、本テストは「accept 後 handshake が走り出すまで」の経路
    /// で独立性を確認する。const 値そのもの (= MAX_PENDING_HANDSHAKES <
    /// MAX_CLIENTS_PER_DAEMON) は const block の static assertion で保証する。
    #[test]
    fn accept_loop_pending_cap_independent_from_clients_cap() {
        // const 比較: 2 つの const が独立に定義されていること (= 同じ値ではない)。
        // 同じ値だと「合算頭打ち」の旧実装に逆戻りしたことに気づけない。
        // const block で compile-time check (clippy::assertions_on_constants 回避)。
        const _: () = assert!(
            MAX_PENDING_HANDSHAKES != MAX_CLIENTS_PER_DAEMON,
            "MAX_PENDING_HANDSHAKES and MAX_CLIENTS_PER_DAEMON must be independent caps"
        );
        const _: () = assert!(
            MAX_PENDING_HANDSHAKES < MAX_CLIENTS_PER_DAEMON,
            "MAX_PENDING_HANDSHAKES should be smaller than MAX_CLIENTS_PER_DAEMON \
             to limit DoS surface"
        );

        // 実機 behavior 確認: attach client が 3 個居る状態で、追加 connect が
        // 即 close されず handshake response を返せる (= pending 枠が独立に存在)。
        let (_sid, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        // 既存 attach: 3 client (= MAX_PENDING_HANDSHAKES より十分小さい)
        let mut attached: Vec<UnixStream> = Vec::new();
        for _ in 0..3 {
            let mut s = client_connect_with_retry(&sock_path);
            let _ = do_client_handshake(&mut s);
            // leader.notify を 1 つ drain (1 つ目だけ leader=true で broadcast を受ける可能性)
            s.set_read_timeout(Some(Duration::from_millis(200)))
                .expect("set");
            let _ = Frame::decode_from(&mut s);
            s.set_read_timeout(None).expect("clear");
            attached.push(s);
        }

        // 追加 connect → handshake 完了するか確認。旧実装でも MAX=64 までは
        // 通るので、ここは主に「regression が起きていない (= cap が下がりすぎて
        // ない / OR 条件が壊れていない)」を見るための smoke test。
        let mut newcomer = client_connect_with_retry(&sock_path);
        newcomer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set");
        let resp = do_client_handshake(&mut newcomer);
        assert!(
            !resp.leader,
            "newcomer should not be leader (1st rw is already leader)"
        );

        // cleanup: kill で daemon を畳む
        newcomer.set_read_timeout(None).expect("clear");
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut attached[0])
        .expect("send kill");
        attached[0].flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    // ───── DR-0013 Phase B: screen.dump / screen.snapshot ─────

    /// `screen.dump.request` (format=ansi, layer=visible) を送ると
    /// `screen.dump.response` が ANSI bytes で返る + serial が echo される。
    #[test]
    fn serve_screen_dump_ansi_returns_state_formatted() {
        use crate::protocol::messages::{
            ScreenDumpFormat as ProtoDumpFormat, ScreenDumpLayer as ProtoDumpLayer,
            ScreenDumpRequest,
        };
        let cmd = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'DUMPMARK\\r\\n'; sleep 30".into(),
        ];
        let (_, sock_path, _dir, handle) = spawn_serve_thread(cmd);

        let mut s = client_connect_with_retry(&sock_path);
        let (_r, redraw) = do_client_handshake_keep_redraw(&mut s);
        let _ = Frame::decode_from(&mut s).expect("leader.notify");
        read_until_contains(&mut s, redraw, b"DUMPMARK");

        // screen.dump.request (format=ansi, layer=visible, serial=42)
        let req = ControlMessage::ScreenDumpRequest(ScreenDumpRequest {
            format: ProtoDumpFormat::Ansi,
            layer: ProtoDumpLayer::Visible,
            rect: None,
            serial: Some(42),
        });
        Frame::cbor_control(req.encode_to_vec().expect("encode"))
            .encode_to(&mut s)
            .expect("send");
        s.flush().expect("flush");

        let msg = next_control(&mut s);
        match msg {
            ControlMessage::ScreenDumpResponse(resp) => {
                assert_eq!(resp.serial, Some(42));
                // ANSI dump は `\x1b` で始まる + marker を含む
                assert!(resp.payload.starts_with(b"\x1b"), "expected ANSI prefix");
                assert!(
                    resp.payload.windows(8).any(|w| w == b"DUMPMARK"),
                    "dump should contain DUMPMARK marker"
                );
            }
            o => panic!("expected ScreenDumpResponse, got {o:?}"),
        }

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// `screen.dump.request` (format=cbor) を送ると CBOR encoded `ScreenSnapshot`
    /// が returns され、decode して内容が確認できる。
    #[test]
    fn serve_screen_dump_cbor_returns_encoded_snapshot() {
        use crate::daemon::screen::ScreenSnapshot;
        use crate::protocol::messages::{
            ScreenDumpFormat as ProtoDumpFormat, ScreenDumpLayer as ProtoDumpLayer,
            ScreenDumpRequest,
        };
        let cmd = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'CBORDUMP'; sleep 30".into(),
        ];
        let (_, sock_path, _dir, handle) = spawn_serve_thread(cmd);

        let mut s = client_connect_with_retry(&sock_path);
        let (_r, redraw) = do_client_handshake_keep_redraw(&mut s);
        let _ = Frame::decode_from(&mut s).expect("leader.notify");
        read_until_contains(&mut s, redraw, b"CBORDUMP");

        let req = ControlMessage::ScreenDumpRequest(ScreenDumpRequest {
            format: ProtoDumpFormat::Cbor,
            layer: ProtoDumpLayer::Visible,
            rect: None,
            serial: None,
        });
        Frame::cbor_control(req.encode_to_vec().expect("encode"))
            .encode_to(&mut s)
            .expect("send");
        s.flush().expect("flush");

        let msg = next_control(&mut s);
        match msg {
            ControlMessage::ScreenDumpResponse(resp) => {
                assert!(resp.serial.is_none());
                // CBOR decode して ScreenSnapshot を取り出す
                let snap: ScreenSnapshot =
                    ciborium::de::from_reader(resp.payload.as_slice()).expect("decode snap");
                // 80x24 default
                assert_eq!(snap.cols, 80);
                assert_eq!(snap.rows, 24);
                // current_seqno は 1 以上 (= byte feed があった)
                assert!(snap.current_seqno >= 1);
                // CBORDUMP の各文字が cells に含まれる
                let texts: String = snap.cells.iter().map(|cp| cp.cell.text.as_str()).collect();
                assert!(texts.contains("CBORDUMP"), "snapshot cells text: {texts}");
            }
            o => panic!("expected ScreenDumpResponse, got {o:?}"),
        }

        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// `screen.dump.request` (layer=scrollback, format=text/plain) を送ると、
    /// 大量出力で visible からスクロールアウトした過去 marker が payload に含まれ、
    /// 同 marker は visible (= 通常の dump) には含まれないことを確認する。
    ///
    /// 設計検証: DR-0013 §8 + §8 Update で「rows-base scrollback ring を Phase C で
    /// 配線」とされた scrollback layer の機能配線テスト。利用側から挙がった
    /// use case (= claude TUI で長文応答が visible からスクロールアウト) が
    /// scrollback layer 経由で解決できることをエンドツーエンドで保証する。
    #[test]
    fn serve_screen_dump_scrollback_text_plain_returns_old_marker() {
        use crate::protocol::messages::{
            ScreenDumpFormat as ProtoDumpFormat, ScreenDumpLayer as ProtoDumpLayer,
            ScreenDumpRequest,
        };
        // viewport 24 行に対し 60 行出力する子コマンド: SCROLLED_OUT_HEAD は最初に出るので
        // 確実に visible からスクロールアウト、VISIBLE_TAIL は最後に出るので visible に残る。
        let cmd = vec![
            "/bin/sh".into(),
            "-c".into(),
            // SCROLLED_OUT_HEAD → 50 行ダミー → VISIBLE_TAIL の構成。
            // viewport 24 行なら SCROLLED_OUT_HEAD は確実に scrollback に押し出される。
            "printf 'SCROLLED_OUT_HEAD\\n'; for i in $(seq 1 50); do printf 'L%d\\n' $i; done; \
             printf 'VISIBLE_TAIL\\n'; sleep 30"
                .into(),
        ];
        let (_, sock_path, _dir, handle) = spawn_serve_thread(cmd);

        let mut s = client_connect_with_retry(&sock_path);
        let (_r, redraw) = do_client_handshake_keep_redraw(&mut s);
        let _ = Frame::decode_from(&mut s).expect("leader.notify");
        // VISIBLE_TAIL が出るまで待って、子の全出力が screen state に反映されたことを保証。
        read_until_contains(&mut s, redraw, b"VISIBLE_TAIL");

        // 1) layer=visible: SCROLLED_OUT_HEAD は含まれない (= スクロールアウト確認)
        let req_visible = ControlMessage::ScreenDumpRequest(ScreenDumpRequest {
            format: ProtoDumpFormat::TextPlain,
            layer: ProtoDumpLayer::Visible,
            rect: None,
            serial: Some(1),
        });
        Frame::cbor_control(req_visible.encode_to_vec().expect("encode"))
            .encode_to(&mut s)
            .expect("send");
        s.flush().expect("flush");
        let visible_payload = match next_control(&mut s) {
            ControlMessage::ScreenDumpResponse(resp) => {
                assert_eq!(resp.serial, Some(1));
                resp.payload
            }
            o => panic!("expected ScreenDumpResponse, got {o:?}"),
        };
        let visible_text = std::str::from_utf8(&visible_payload).expect("utf8");
        assert!(
            visible_text.contains("VISIBLE_TAIL"),
            "visible should contain VISIBLE_TAIL: {visible_text:?}"
        );
        assert!(
            !visible_text.contains("SCROLLED_OUT_HEAD"),
            "visible should NOT contain SCROLLED_OUT_HEAD (it should have scrolled out): {visible_text:?}"
        );

        // 2) layer=scrollback: SCROLLED_OUT_HEAD が含まれる、VISIBLE_TAIL は含まれない
        let req_sb = ControlMessage::ScreenDumpRequest(ScreenDumpRequest {
            format: ProtoDumpFormat::TextPlain,
            layer: ProtoDumpLayer::Scrollback,
            rect: None,
            serial: Some(2),
        });
        Frame::cbor_control(req_sb.encode_to_vec().expect("encode"))
            .encode_to(&mut s)
            .expect("send");
        s.flush().expect("flush");
        let sb_payload = match next_control(&mut s) {
            ControlMessage::ScreenDumpResponse(resp) => {
                assert_eq!(resp.serial, Some(2));
                resp.payload
            }
            o => panic!("expected ScreenDumpResponse, got {o:?}"),
        };
        let sb_text = std::str::from_utf8(&sb_payload).expect("utf8");
        assert!(
            sb_text.contains("SCROLLED_OUT_HEAD"),
            "scrollback should contain SCROLLED_OUT_HEAD: {sb_text:?}"
        );
        assert!(
            !sb_text.contains("VISIBLE_TAIL"),
            "scrollback should NOT contain VISIBLE_TAIL (still in visible): {sb_text:?}"
        );

        // 3) layer=both: 両方含まれる
        let req_both = ControlMessage::ScreenDumpRequest(ScreenDumpRequest {
            format: ProtoDumpFormat::TextPlain,
            layer: ProtoDumpLayer::Both,
            rect: None,
            serial: Some(3),
        });
        Frame::cbor_control(req_both.encode_to_vec().expect("encode"))
            .encode_to(&mut s)
            .expect("send");
        s.flush().expect("flush");
        let both_payload = match next_control(&mut s) {
            ControlMessage::ScreenDumpResponse(resp) => {
                assert_eq!(resp.serial, Some(3));
                resp.payload
            }
            o => panic!("expected ScreenDumpResponse, got {o:?}"),
        };
        let both_text = std::str::from_utf8(&both_payload).expect("utf8");
        assert!(
            both_text.contains("SCROLLED_OUT_HEAD"),
            "both should contain SCROLLED_OUT_HEAD: {both_text:?}"
        );
        assert!(
            both_text.contains("VISIBLE_TAIL"),
            "both should contain VISIBLE_TAIL: {both_text:?}"
        );
        // SCROLLED_OUT_HEAD は VISIBLE_TAIL より前 (= 時系列順、scrollback 先)
        let pos_head = both_text.find("SCROLLED_OUT_HEAD").expect("head present");
        let pos_tail = both_text.find("VISIBLE_TAIL").expect("tail present");
        assert!(
            pos_head < pos_tail,
            "SCROLLED_OUT_HEAD must precede VISIBLE_TAIL in both layer (chronological): {both_text:?}"
        );

        // cleanup
        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// `screen.snapshot.request` を送ると include 指定された component だけが
    /// `Some(...)` で返り、未指定の component は `None` のまま。
    #[test]
    fn serve_state_snapshot_returns_requested_components_only() {
        use crate::protocol::messages::{
            ScreenBufferKind, SnapshotComponent, StateSnapshotRequest,
        };
        let (_, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s = client_connect_with_retry(&sock_path);
        let _r = do_client_handshake(&mut s);
        let _ = Frame::decode_from(&mut s).expect("leader.notify");

        let req = ControlMessage::StateSnapshotRequest(StateSnapshotRequest {
            include: vec![
                SnapshotComponent::Cursor,
                SnapshotComponent::Mode,
                SnapshotComponent::WindowSize,
                SnapshotComponent::Buffer,
                SnapshotComponent::SequenceNo,
            ],
            serial: Some(7),
        });
        Frame::cbor_control(req.encode_to_vec().expect("encode"))
            .encode_to(&mut s)
            .expect("send");
        s.flush().expect("flush");

        let msg = next_control(&mut s);
        match msg {
            ControlMessage::StateSnapshotResponse(resp) => {
                assert_eq!(resp.serial, Some(7));
                // 未指定 → None
                assert!(resp.cells.is_none(), "cells must be None");
                assert!(resp.scrollback.is_none(), "scrollback must be None");
                // 指定 → Some
                assert!(resp.cursor.is_some(), "cursor must be Some");
                assert!(resp.mode.is_some(), "mode must be Some");
                assert!(resp.window_size.is_some(), "window_size must be Some");
                assert_eq!(resp.buffer, Some(ScreenBufferKind::Primary));
                assert!(resp.sequence_no.is_some(), "sequence_no must be Some");
                let ws = resp.window_size.unwrap();
                assert_eq!(ws.rows, 24);
                assert_eq!(ws.cols, 80);
            }
            o => panic!("expected StateSnapshotResponse, got {o:?}"),
        }

        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// `screen.snapshot.request` で `include` が空なら ProtocolMalformed を返す。
    #[test]
    fn serve_state_snapshot_empty_include_is_rejected() {
        use crate::protocol::messages::StateSnapshotRequest;
        let (_, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        let mut s = client_connect_with_retry(&sock_path);
        let _r = do_client_handshake(&mut s);
        let _ = Frame::decode_from(&mut s).expect("leader.notify");

        let req = ControlMessage::StateSnapshotRequest(StateSnapshotRequest {
            include: vec![],
            serial: None,
        });
        Frame::cbor_control(req.encode_to_vec().expect("encode"))
            .encode_to(&mut s)
            .expect("send");
        s.flush().expect("flush");

        let msg = next_control(&mut s);
        match msg {
            ControlMessage::Error(e) => {
                assert_eq!(e.code, ErrorCode::ProtocolMalformed);
            }
            o => panic!("expected Error(ProtocolMalformed), got {o:?}"),
        }

        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    /// `screen.dump.request` を cap negotiation せずに送ると
    /// `unsupported-capability` を返す。client は handshake で screen-dump-v1 を
    /// 含めなければ MVP_CAPS から除外されて intersect される。
    #[test]
    fn serve_screen_dump_without_cap_is_rejected() {
        use crate::protocol::messages::{
            ScreenDumpFormat as ProtoDumpFormat, ScreenDumpLayer as ProtoDumpLayer,
            ScreenDumpRequest,
        };
        let (_, sock_path, _dir, handle) = spawn_serve_thread(long_running_cmd());

        // handshake は data + lock のみ (= screen-dump-v1 を要求しない)
        let mut s = client_connect_with_retry(&sock_path);
        let req = ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: vec!["data".into(), "lock".into()],
            mode: Mode::Rw,
            exclusive: false,
            detach_others: false,
            token: None,
        });
        Frame::cbor_control(req.encode_to_vec().expect("encode"))
            .encode_to(&mut s)
            .expect("send");
        s.flush().expect("flush");
        // handshake.response を取り出して intersect が data + lock のみであることを確認
        let resp_frame = Frame::decode_from(&mut s).expect("response");
        match ControlMessage::decode_from(resp_frame.body.as_slice()).expect("decode") {
            ControlMessage::HandshakeResponse(r) => {
                assert!(r.caps.iter().any(|c| c == "data"));
                assert!(r.caps.iter().any(|c| c == "lock"));
                assert!(!r.caps.iter().any(|c| c == "screen-dump-v1"));
            }
            o => panic!("expected HandshakeResponse, got {o:?}"),
        }
        discard_attach_redraw(&mut s);

        // leader.notify を drain (= 1st client は leader=true で broadcast を受ける)
        let _ = Frame::decode_from(&mut s).expect("leader.notify");

        // screen.dump.request 送信 → unsupported-capability
        let dreq = ControlMessage::ScreenDumpRequest(ScreenDumpRequest {
            format: ProtoDumpFormat::Ansi,
            layer: ProtoDumpLayer::Visible,
            rect: None,
            serial: None,
        });
        Frame::cbor_control(dreq.encode_to_vec().expect("encode"))
            .encode_to(&mut s)
            .expect("send");
        s.flush().expect("flush");
        let msg = next_control(&mut s);
        match msg {
            ControlMessage::Error(e) => {
                assert_eq!(e.code, ErrorCode::UnsupportedCapability);
            }
            o => panic!("expected unsupported-capability Error, got {o:?}"),
        }

        Frame::cbor_control(
            ControlMessage::Kill(Kill {
                signal: None,
                wait: true,
            })
            .encode_to_vec()
            .expect("encode"),
        )
        .encode_to(&mut s)
        .expect("send");
        s.flush().expect("flush");
        let _ = handle.join().expect("daemon thread");
    }

    // === DR-0016 Phase 4 配線 unit tests ===

    /// DR-0016 §3: `sig_num_to_name` は nix 既知 signal を canonical 名で返す。
    #[test]
    fn sig_num_to_name_returns_canonical_name_for_known_signal() {
        let tstp = nix::sys::signal::Signal::SIGTSTP as i32;
        assert_eq!(sig_num_to_name(tstp), "SIGTSTP");
        let cont = nix::sys::signal::Signal::SIGCONT as i32;
        assert_eq!(sig_num_to_name(cont), "SIGCONT");
    }

    /// 未知 signal 番号は `SIG<N>` の fallback 名を返す (= panic しない)。
    #[test]
    fn sig_num_to_name_falls_back_to_sig_n_for_unknown() {
        // 0 / 巨大値などは Signal::try_from で Err、fallback に乗る。
        assert_eq!(sig_num_to_name(99999), "SIG99999");
    }

    /// DR-0016 §3 4 段階 — `record_child_continued` は registry に
    /// `ChildContinuedObserved` を 1 件 push する。pid は呼び出し側で渡したものを乗せる。
    #[test]
    fn record_child_continued_pushes_lifecycle_event() {
        use crate::protocol::messages::{InputSecrecy, RecordDirection, RecordFormat};
        use std::path::Path;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cont.jsonl");
        let state = SessionState::default();
        let req = crate::protocol::messages::RecordStartRequest {
            direction: RecordDirection::Both,
            format: RecordFormat::Jsonl,
            output_path: path.to_string_lossy().into_owned(),
            max_bytes: None,
            max_duration_ms: None,
            // record-all (= start が redact-after-prompt を reject するため、lifecycle
            // 記録の意図を保ったまま受理される policy を使う、DR-0016 §6 interim)。
            input_secrecy: InputSecrecy::RecordAll,
            prompt_pattern: None,
        };
        let session = crate::daemon::record::SessionInfo {
            session_id: "t".into(),
            daemon_pid: 1,
            daemon_boot_id: "boot".into(),
            argv: vec!["sh".into()],
            cwd: "/".into(),
        };
        let id = state.record_registry.start(&req, 1, session).unwrap();
        record_child_continued(&state, nix::unistd::Pid::from_raw(4242));
        state.record_registry.stop(id).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        // header + 1 lifecycle event
        assert_eq!(lines.len(), 2, "lines = {lines:?}");
        let v: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v["ev"], "child-continued-observed");
        assert_eq!(v["sig_name"], "SIGCONT");
        assert_eq!(v["pid"], 4242);
        let _ = Path::new(&path); // keep path borrow alive
    }
}

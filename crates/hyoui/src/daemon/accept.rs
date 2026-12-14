//! Socket accept + handshake worker pool (DR-0009 Phase D で `session.rs` から分離)。
//!
//! ## 構成
//!
//! - [`PendingHandshake`]: serve_loop が握る in-flight な handshake worker entry
//! - [`AcceptedClient`]: 新規 client の accept 結果 (ClientHandle + leader 判定)
//! - [`HandshakeStageOk`]: worker thread → main thread 間の中間結果 type alias
//! - [`spawn_handshake_worker`]: 1 client accept + handshake 用 worker thread spawn
//! - [`do_handshake_stage`]: worker 内で走る handshake frame 受信 + token 検証
//! - [`finalize_accepted_client`]: main thread 側 leader 判定 + `ClientHandle` 構築 +
//!   response を送信 queue に積む
//! - [`process_pending_handshakes`]: serve_loop の各 iteration で完了 worker を取り込む
//! - [`unix_stream_from_owned_fd`]: `OwnedFd` → `UnixStream` の意図明示 helper
//! - [`HANDSHAKE_TIMEOUT`] / [`MAX_PENDING_HANDSHAKES`] const
//! - [`constant_time_eq`]: token 比較用の constant-time 比較
//!
//! ## session.rs / 他 module との接続
//!
//! - 入口: `serve_loop` は `spawn_handshake_worker` で 1 worker を spawn して
//!   `pending_handshakes` に push。`process_pending_handshakes` で完了済を `clients` に
//!   integrate する (= leader 判定 + mode.change broadcast)。
//! - 依存方向: accept.rs → broadcast.rs / lock.rs (片方向、DR-0009 §module DAG)。
//!   broadcast.rs から accept.rs を呼ぶ経路は無い。

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Instant;

use crate::Error;
use crate::protocol::messages::{
    ErrorCode, ErrorMessage, LeaderNotify, MAX_CAP_LEN, MAX_CAPS_COUNT, MAX_TOKEN_LEN, ModeChange,
    ScreenWindowSize, SessionMode,
};
use crate::protocol::{
    ControlMessage, Frame, HandshakeRequest, HandshakeResponse, MVP_CAPS, TYPE_CBOR_CONTROL,
    intersect_caps,
};
use crate::sys::UnixSock;
use crate::sys::clock::now_unix_ms;

use super::DaemonConfig;
use super::broadcast::{
    CLOSE_FLUSH_TIMEOUT, ClientHandle, ClosingClient, SharedBytes, admit_closing,
    broadcast_control, enqueue_for_client, retire_client, send_control,
};
use super::lock::{SessionState, elevate_next_leader, should_assign_leader};
use super::reducer::{self, DaemonState, translate};
use super::screen::{ScreenState, build_attach_redraw};

/// handshake (= 1 client の HandshakeRequest 受信 + token 検証) を完了
/// させるまでの上限時間。これを超過した pending handshake は socket close して
/// 当該 worker thread の流れを中断する (= slow-loris DoS 防止)。
///
/// 旧実装は accept 後 `Frame::decode_from` を同期 blocking で呼び、悪意 client が
/// 1 byte ずつ送って handshake を遅延させると `serve_loop` 全体が止まっていた。
/// 現実装では handshake を別 thread に切り出し、本 timeout で個別に頭打ちする。
pub(super) const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// daemon が同時に走らせて良い pending handshake worker 数の上限。
///
/// 旧実装は `MAX_CLIENTS_PER_DAEMON` (= 64) と同じ値で **合算頭打ち**
/// していたため、正常 attach 64 client が居る状態では新規接続が無条件に reject
/// されていた (= 「64 client 占有しただけで以降の attach 不能」運用事故)。
/// 現実装では pending と attached を **独立 cap** にし、handshake 中の slow-loris
/// 攻撃面 (= pending) と legit client 数 (= attached) を別々に制御する:
///
/// - `MAX_CLIENTS_PER_DAEMON = 64`: 確立済 attach の上限
/// - `MAX_PENDING_HANDSHAKES = 16`: handshake 中 (= 確立前) の上限
///
/// 「64 client + 16 pending」が許容される設計。pending は worker thread + socket fd
/// の cost なので clients より小さく設定 (≈ 1/4) し、DoS 攻撃面を抑える。
pub(super) const MAX_PENDING_HANDSHAKES: usize = 16;

/// 2 つの byte slice を constant-time で比較 (= timing attack 耐性)。
///
/// 同 UID 信頼境界では timing leak の悪用余地は薄いが、token 比較に使う
/// 値は副作用ゼロの簡易実装。長さ違いは即 `false` で抜けるため厳密 constant
/// time ではないが、長さ自体を秘匿する必要はない。
pub(super) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// 新規 client の accept 結果。
pub(super) struct AcceptedClient {
    pub(super) handle: ClientHandle,
    /// この client が leader として確定されたか (= leader assignment)。
    pub(super) became_leader: bool,
    /// `--detach-others` 要求 (DR-0020 §4)。push 完了後に自分以外の全 client を
    /// drop して奪取する。
    pub(super) detach_others: bool,
}

/// handshake worker thread が完了時に返す中間結果。
///
/// 成功時は (stream, req, intersect) を main thread (= serve_loop) に渡し、main thread 側で
/// leader 判定 + `ClientHandle` 構築 + response の enqueue を行う。worker は stream を手放した
/// 後は socket に触らない。
/// 失敗時 (= protocol error / token mismatch) は worker が socket に error frame を
/// 送ってから socket を drop し、本構造体は `Err` で main thread に届く。
pub(super) type HandshakeStageOk = (UnixStream, HandshakeRequest, Vec<String>);

/// pending handshake (= worker thread が走っている in-flight な handshake)。
///
/// `rx` に worker が完了結果を流す。`started_at` から `HANDSHAKE_TIMEOUT` を超えても
/// 完了しない場合は serve_loop が drop する (= socket を drop することで worker の
/// pending read が EBADF / read error で抜け、thread が自然終了する)。
///
/// **slow-loris 対策の本体**: worker thread は accepted UnixStream に
/// `set_read_timeout` / `set_write_timeout` を設定してから handshake を decode する。
/// 悪意 client が byte をだらだら送っても、socket の read/write が timeout で
/// 失敗するので thread は HANDSHAKE_TIMEOUT 以内に必ず終わる。
pub(super) struct PendingHandshake {
    rx: std::sync::mpsc::Receiver<Result<HandshakeStageOk, Error>>,
    started_at: Instant,
    /// 完了通知前に accept したことが分かる「socket を握っている worker」の
    /// JoinHandle。timeout 時に main thread から socket を切る経路は無いが、
    /// worker 自身が `set_*_timeout` で抜けるため放置で OK。drop で detached する
    /// (= join しない)。
    _worker: std::thread::JoinHandle<()>,
}

/// listener から 1 client を accept し、handshake を別 thread で進める。
///
/// 戻り値の [`PendingHandshake`] の `rx` が `Ok((stream, req, intersect))` を
/// 通知してきたら、`finalize_accepted_client` で `ClientHandle` 構築 + response の enqueue
/// + leader 判定をする。`Err` なら worker が既に error frame 送信済 → drop で完了。
///
/// Design rationale (DR-0037 段階 4): worker が error frame を書くのは blocking の
/// `write_all` (write timeout 付き) のままにする。この socket は worker が単独で持ち、
/// O_NONBLOCK にならず (O_NONBLOCK は `ClientHandle::new` が main thread で付ける)、失敗時は
/// worker が drop する。serve loop の送信 queue と同じ open file description を blocking の
/// write が共有することは無い。handshake の loop 内化 (段 6) で worker ごと無くなる。
///
/// **同期 blocking 部分は `listener.accept()` のみ** (= kernel level)。handshake
/// frame 受信は worker thread に切り出すため、悪意 client が serve_loop を止める
/// ことはできない。
pub(super) fn spawn_handshake_worker(
    listener: &UnixSock,
    config: &DaemonConfig,
) -> Result<PendingHandshake, Error> {
    let fd: OwnedFd = listener.accept()?;
    let stream = unix_stream_from_owned_fd(fd);

    // handshake 用の read/write を時間で頭打ち。slow-loris client が
    // byte をだらだら送っても、socket I/O が EWOULDBLOCK で error 化して worker が
    // HANDSHAKE_TIMEOUT 以内に必ず終わる。
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

    let mut stream = stream;
    let expected_token = config.expected_token.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<HandshakeStageOk, Error>>(1);

    let worker = std::thread::Builder::new()
        .name("hyoui-handshake".into())
        .spawn(move || {
            let result = do_handshake_stage(&mut stream, expected_token.as_deref());
            match result {
                Ok((req, intersect)) => {
                    let _ = tx.send(Ok((stream, req, intersect)));
                }
                Err(e) => {
                    // worker は error frame 送信済 (do_handshake_stage 内)。
                    // socket は ここで drop → close される。
                    let _ = tx.send(Err(e));
                }
            }
        })
        .map_err(|_| Error::Invalid("failed to spawn handshake worker"))?;

    Ok(PendingHandshake {
        rx,
        started_at: Instant::now(),
        _worker: worker,
    })
}

/// worker thread 側で実行する handshake 受信 + token 検証 stage。
///
/// 成功時: (req, intersect) を返す。**response はまだ送らない** (= leader 判定が
/// 必要なので main thread に任せる)。
/// 失敗時: 可能なら socket に error frame を送ってから `Err` を返す。
fn do_handshake_stage(
    stream: &mut UnixStream,
    expected_token: Option<&str>,
) -> Result<(HandshakeRequest, Vec<String>), Error> {
    let frame = Frame::decode_from(stream)
        .map_err(|_| Error::Invalid("failed to decode handshake frame"))?;
    if frame.ty != TYPE_CBOR_CONTROL {
        return Err(Error::Invalid("handshake frame must be CBOR control"));
    }
    let msg = ControlMessage::decode_from(frame.body.as_slice())
        .map_err(|_| Error::Invalid("handshake CBOR decode failed"))?;
    let req = match msg {
        ControlMessage::HandshakeRequest(r) => r,
        _ => return Err(Error::Invalid("first message must be handshake.request")),
    };

    // 認証 (token 検証) より前に caps / token の長さを cap する。
    // 旧実装は serde decode 通過した HandshakeRequest を無条件で握っており、
    // 1 worker あたり 16 MiB frame 上限ぎりぎりの caps/token を保持できた。
    // `MAX_PENDING_HANDSHAKES = 64` と組み合わさると認証前段階で
    // 1 GiB 級 transient peak が成立する (= memory exhaustion DoS)。
    // 違反は ProtocolMalformed として明示 error 通知 → worker drop で
    // 当該 memory を即解放する。
    if let Err(msg) = validate_handshake_lengths(&req) {
        let body = ControlMessage::Error(ErrorMessage {
            code: ErrorCode::ProtocolMalformed,
            message: msg.into(),
            details: None,
        })
        .encode_to_vec()
        .map_err(|_| Error::Invalid("handshake length error encode failed"))?;
        let _ = Frame::cbor_control(body).encode_to(stream);
        return Err(Error::Invalid("handshake field length exceeds limit"));
    }

    // token validation: `config.expected_token` が Some なら client が同一 token を
    // 提示する必要あり。不一致なら handshake を拒否。constant-time 比較で timing leak
    // 回避。
    // `req.token = None` を空文字列と等価に扱うと、`expected_token = Some("")` を
    // 運用ミスで設定した時に全 client が free pass で通過してしまう。
    // → `req.token` が `None` の場合は明示的に mismatch 扱い、`Some(s)` の場合のみ
    // constant_time_eq で比較する。
    if let Some(expected) = expected_token {
        let token_ok = match req.token.as_deref() {
            Some(provided) => constant_time_eq(expected.as_bytes(), provided.as_bytes()),
            None => false,
        };
        if !token_ok {
            let body = ControlMessage::Error(ErrorMessage {
                code: ErrorCode::AuthTokenMismatch,
                message: "handshake token does not match daemon configuration".into(),
                details: None,
            })
            .encode_to_vec()
            .map_err(|_| Error::Invalid("auth error encode failed"))?;
            let _ = Frame::cbor_control(body).encode_to(stream);
            return Err(Error::Invalid("handshake token mismatch"));
        }
    }

    let mvp: Vec<String> = MVP_CAPS.iter().map(|s| (*s).to_string()).collect();
    let intersect = intersect_caps(&req.caps, &mvp);

    Ok((req, intersect))
}

/// `HandshakeRequest` の caps / token の長さを cap する。
///
/// 違反時は人間可読な reason を `Err` で返す。caller は ProtocolMalformed の
/// error frame として client に通知してから worker を drop する。
fn validate_handshake_lengths(req: &HandshakeRequest) -> Result<(), &'static str> {
    if req.caps.len() > MAX_CAPS_COUNT {
        return Err("handshake.request.caps exceeds MAX_CAPS_COUNT");
    }
    for cap in &req.caps {
        if cap.len() > MAX_CAP_LEN {
            return Err("handshake.request.caps[*] exceeds MAX_CAP_LEN");
        }
    }
    if let Some(tok) = req.token.as_deref()
        && tok.len() > MAX_TOKEN_LEN
    {
        return Err("handshake.request.token exceeds MAX_TOKEN_LEN");
    }
    Ok(())
}

/// handshake worker から届いた中間結果を `AcceptedClient` に整える。
///
/// このタイミングで main thread の `clients` 列を見て leader 判定をし、response を
/// 送信 queue に積む (= leader 判定の snapshot を「handshake 完了時点」に揃えるため、
/// 並列 handshake 同士でも leader 重複は発生しない)。
///
/// `ClientHandle::new` が socket を O_NONBLOCK にする (DR-0037 段階 4)。response も拒否の
/// error も送信 queue に積むだけで、socket への書き込みは serve loop が nonblocking で行う。
/// 拒否した接続は `Err(Some(closing))` で返し、呼び出し側が closing に入れて error を
/// 書き終えてから close する。`Err(None)` は socket の設定に失敗した等で、そのまま close する。
/// screen state の寸法を wire 表現にする (DR-0044 の handshake `window-size`)。
fn screen_window_size(screen_state: &ScreenState) -> ScreenWindowSize {
    let (rows, cols) = screen_state.size();
    ScreenWindowSize { rows, cols }
}

fn finalize_accepted_client(
    stage: HandshakeStageOk,
    config: &DaemonConfig,
    client_id: u64,
    clients: &[ClientHandle],
    other_pending: usize,
    child_stopped: bool,
    window_size: ScreenWindowSize,
) -> Result<AcceptedClient, Option<ClosingClient>> {
    let (stream, req, intersect) = stage;

    let mut handle = ClientHandle::new(
        client_id,
        req.mode,
        false,
        intersect.clone(),
        stream,
        config.client_buffer_bytes,
    )
    .map_err(|_| None)?;

    // handshake 段の attach 拒否 helper (= error response を送信 queue に積んで closing に
    // 移す。process_pending_handshakes が closing に入れ、client は push されない)。
    let reject = |handle: ClientHandle, message: &str| -> Option<ClosingClient> {
        use crate::protocol::messages::{ErrorCode, ErrorMessage};
        let _ = send_control(
            &handle,
            ControlMessage::Error(ErrorMessage {
                code: ErrorCode::ModeNotAllowed,
                message: message.into(),
                details: None,
            }),
        );
        handle.into_closing(Instant::now() + CLOSE_FLUSH_TIMEOUT)
    };

    // kawaz 裁定 (2026-07-29): `attach --exclusive` / `--detach-others` は CLI の
    // parse 段で拒否するため、以下 2 つの判定に **attach client から到達する経路は無い**。
    // `detach_others` は `hyoui kill` (= terminate 時に true) が今も使うため残す。
    // `exclusive` は現状 producer が居ないが、handshake field は protocol に残っており
    // 外部 client (= hyoui-web 等) から送られうるので判定は維持する。
    //
    // `--detach-others` (= 他 client の奪取) は破壊的
    // 操作なので Ro 観察者には許さない (= `Detach{Others/All}` の ensure_not_ro と
    // 同じ権限ゲートを handshake 経路にも適用)。
    if req.detach_others && matches!(req.mode, crate::protocol::Mode::Ro) {
        return Err(reject(
            handle,
            "attach --detach-others denied: read-only client は他 client を奪取できません \
             (= rw / rw-no-leader で attach してください)。",
        ));
    }

    // DR-0020 §4: `--exclusive` (= 自分以外の rw client が
    // 居る場合は attach を拒否)。rw client = 書き込み権を持つ client (= Mode::Rw /
    // RwNoLeader、Ro 観察者は除外)。
    //
    // Semantics: exclusive は **attach 時点のスナップショット
    // 判定** であり、成立後の継続的な占有保証 (= 後着 rw を弾き続ける) はしない
    // (= それは lock の領域、DR-0006 §7)。スナップショットには確立済 `clients` に
    // 加えて、同時点で観測可能な **in-flight handshake (= `other_pending`)** も含める:
    // pending は mode 未確定 (= worker が HandshakeRequest を受信処理中) のため、
    // rw か ro か判別できず **安全側 (= 拒否) に倒す**。これにより「pending 中の rw が
    // 後から成立して exclusive が素通り」する判定漏れを防ぐ。
    //
    // `--detach-others` 併用時は exclusive 判定を
    // **スキップ** する (= 奪取 → 占有の順)。併用の意味は「排他的に乗っ取る」が自然
    // であり、奪取が先に立つ以上、既存 rw / pending の存在は拒否理由にならない
    // (= 奪取後は自分だけが残るので占有は自動的に成立する)。
    if req.exclusive && !req.detach_others {
        use crate::protocol::Mode;
        let other_rw = clients
            .iter()
            .any(|c| matches!(c.mode, Mode::Rw | Mode::RwNoLeader));
        if other_rw || other_pending > 0 {
            return Err(reject(
                handle,
                "attach --exclusive denied: 他に rw client が attach 中、\
                 または handshake 進行中の接続があります (= 占有要求を満たせない)。\
                 --detach-others で奪取するか、他 client が抜けてから再試行してください。",
            ));
        }
    }

    let became_leader = should_assign_leader(clients, req.mode);
    handle.leader = became_leader;

    let response = HandshakeResponse {
        caps: intersect,
        session_id: config.session_id.clone(),
        client_id,
        leader: became_leader,
        mode: req.mode,
        child_stopped,
        // DR-0044: 接続時点の画面寸法。以後の変化は resize.notify で届く。値は
        // screen state の寸法で、直後に積む attach 復元 redraw と同じ grid を指す。
        window_size: Some(window_size),
    };
    // 空の queue に積む最初の frame なので overflow しない (= 失敗は encode error だけ)。
    if !send_control(&handle, ControlMessage::HandshakeResponse(response)) {
        return Err(None);
    }

    Ok(AcceptedClient {
        handle,
        became_leader,
        detach_others: req.detach_others,
    })
}

/// pending handshake worker の状態を更新する。
///
/// 各 entry に対し:
/// - `try_recv` で完了通知が来ていれば、`Ok` なら `finalize_accepted_client` →
///   `clients` に push + leader/mode.change broadcast (拒否なら error を積んで `closing` へ)。
///   `Err` なら drop で完了。
/// - `started_at + HANDSHAKE_TIMEOUT` を超過していたら強制 drop (= 残った socket は
///   worker thread が `set_read_timeout` で抜け次第 close する)。
///
/// drop すべきものは即除去するため `Vec::retain_mut` で in-place 更新する。
///
/// DR-0013 §4 Phase A: new client を整列した直後に
/// [`build_attach_redraw`] で生成した raw bytes を送って画面を復元する。
/// `screen_state.sync_in_progress()` が true (= DEC sync update 中) の場合は
/// 即時 redraw を送らず、`pending_redraws` に client_id を積んで sync 終了後
/// に caller (= `serve_loop`) が flush する。
#[allow(clippy::too_many_arguments)]
pub(super) fn process_pending_handshakes(
    pending_handshakes: &mut Vec<PendingHandshake>,
    config: &DaemonConfig,
    next_client_id: &mut u64,
    clients: &mut Vec<ClientHandle>,
    state: &mut SessionState,
    daemon_state: &mut DaemonState,
    overflow_ids: &mut Vec<u64>,
    screen_state: &ScreenState,
    pending_redraws: &mut Vec<u64>,
    closing: &mut Vec<ClosingClient>,
) {
    // 完了 / 失敗 / timeout の 3 状態に分岐して 1 つずつ処理する。
    let mut i = 0;
    while i < pending_handshakes.len() {
        // try_recv で完了確認
        match pending_handshakes[i].rx.try_recv() {
            Ok(Ok(stage)) => {
                let _entry = pending_handshakes.remove(i);
                // finalize: leader 判定 + ClientHandle 構築 + response の enqueue。
                // exclusive 判定用に「自分以外の in-flight handshake 数」(= 自 entry を
                // remove した後の残数) を渡す (= 同一周回で観測可能な pending の取りこぼし防止)。
                let other_pending = pending_handshakes.len();
                match finalize_accepted_client(
                    stage,
                    config,
                    *next_client_id,
                    clients,
                    other_pending,
                    state.child_stopped(),
                    screen_window_size(screen_state),
                ) {
                    Ok(accepted) => {
                        *next_client_id += 1;
                        let new_id = accepted.handle.id;
                        let became_leader = accepted.became_leader;
                        // DR-0020 §4: `--detach-others` (= push 後に自分以外を奪取)。
                        let want_detach_others = accepted.detach_others;
                        let mode_change_for_locked =
                            daemon_state.lock.holder().map(|holder| ModeChange {
                                session_mode: SessionMode::Locked,
                                lock_holder: Some(holder),
                                client_mode: None,
                            });
                        if let Some(mc) = mode_change_for_locked.as_ref() {
                            // accept した client に「現在 lock 中」を通知
                            let _ = send_control(&accepted.handle, ControlMessage::ModeChange(*mc));
                        }
                        // DR-0013 §4 Phase A: handshake response を積んだ直後に
                        // screen state からの redraw bytes を当該 client にだけ
                        // 送る。生 byte は raw_data frame (= TYPE_RAW_DATA) で送る
                        // ため、client 側は通常 attach フローでそのまま stdout に
                        // 流せば detach 時の画面が復元される (§4 + §10)。
                        if screen_state.sync_in_progress() {
                            // sync 中は中途半端な state を送らない (= §4 Phase A の
                            // sync deferral)。sync 終了後に caller が flush する。
                            pending_redraws.push(new_id);
                        } else {
                            send_initial_attach_redraw(&accepted.handle, screen_state);
                        }
                        let new_mode = accepted.handle.mode;
                        clients.push(accepted.handle);
                        // DR-0016 §3: client-attached lifecycle event。handshake 完了 +
                        // ClientHandle 登録完了の直後で push する (= 全 record sink に届く)。
                        state.record_registry.push_lifecycle(
                            super::record::LifecycleEvent::ClientAttached {
                                client_id: new_id,
                                mode: new_mode,
                                ts_unix_ms: now_unix_ms(),
                            },
                        );
                        if became_leader {
                            // 他 client に新 leader を通知 (= 新 client 自身は handshake.response
                            // で leader=true を受け取り済みだが、broadcast でも届く)
                            overflow_ids.extend(broadcast_control(
                                clients,
                                &ControlMessage::LeaderNotify(LeaderNotify {
                                    client_id: Some(new_id),
                                }),
                            ));
                        }

                        // DR-0020 §4: `--detach-others` (= 奪取)。新 client (= new_id) 以外の
                        // 全 client を drop し、leader cascade / lock auto-release を serve_loop
                        // と同じ規律で処理する。leader が消えた場合は elevate_next_leader が
                        // 残った client (= 新 client) を昇格させる (= 奪取側が leader を取る)。
                        if want_detach_others {
                            // 奪取対象には確立済 `clients` だけで
                            // なく **in-flight handshake (= pending)** も含める。entry の
                            // drop で rx が閉じ、worker 側が socket を close するため
                            // (= channel send 失敗 or buffer 内 stage の drop で stream が
                            // 落ちる)、成立しかけの接続は handshake 失敗として終わる。
                            // 「error response を返してから drop」よりも、既存の timeout
                            // 強制 drop と同じ経路 (= entry drop に一本化) が素直で、
                            // worker が socket を所有している構造とも整合する。
                            pending_handshakes.clear();
                            let mut dropped_any_leader = false;
                            // DR-0025 Phase 2-α2: 奪取された client の detach を reducer
                            // 経路 (Client → Lock の ClientDisconnected dispatch → holder
                            // なら ClientBroadcast(ModeChange)) に流す。effect はループ後
                            // (= LeaderNotify の後) に execute し、既存の broadcast 順序
                            // 「drop 群 → LeaderNotify → ModeChange」を保存する
                            // (= serve_loop の drop cascade と同一規律)。
                            let mut detach_effects: Vec<reducer::Effect> = Vec::new();
                            let mut k = clients.len();
                            while k > 0 {
                                k -= 1;
                                if clients[k].id == new_id {
                                    continue;
                                }
                                let ch = clients.remove(k);
                                let detached_id = ch.id;
                                if ch.leader {
                                    dropped_any_leader = true;
                                }
                                detach_effects.extend(reducer::handle(
                                    daemon_state,
                                    translate::client_detached(detached_id),
                                ));
                                retire_client(closing, ch);
                                state.record_registry.push_lifecycle(
                                    super::record::LifecycleEvent::ClientDetached {
                                        client_id: detached_id,
                                        ts_unix_ms: now_unix_ms(),
                                    },
                                );
                            }
                            if dropped_any_leader {
                                let new_leader = elevate_next_leader(clients);
                                overflow_ids.extend(broadcast_control(
                                    clients,
                                    &ControlMessage::LeaderNotify(LeaderNotify {
                                        client_id: new_leader,
                                    }),
                                ));
                            }
                            // holder が奪取された場合の ModeChange(Rw) broadcast は蓄積
                            // effect の execute が担う (= 実行位置は LeaderNotify の後、
                            // serve_loop の drop cascade と同一規律)。
                            reducer::execute_with_feedback(
                                daemon_state,
                                detach_effects,
                                clients,
                                overflow_ids,
                            );
                        }
                    }
                    Err(rejected) => {
                        // 拒否: error を書き終えてから close する (closing へ)。
                        // socket の設定失敗等 (None) はそのまま close。
                        if let Some(c) = rejected {
                            admit_closing(closing, c);
                        }
                    }
                }
                // remove したので i は変えない
            }
            Ok(Err(_)) => {
                // worker 側で error frame 送信済 → ここで drop で完了
                pending_handshakes.remove(i);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                // 未完了。timeout 判定だけする
                if pending_handshakes[i].started_at.elapsed() >= HANDSHAKE_TIMEOUT {
                    // 5s 経過しても完了しない = slow-loris の可能性が高い。
                    // PendingHandshake を drop する (= rx を drop する)。worker は
                    // socket の read/write timeout (= 同じく HANDSHAKE_TIMEOUT) で
                    // ほぼ同時に抜けるため、deadlock せず thread は自然終了する。
                    pending_handshakes.remove(i);
                } else {
                    i += 1;
                }
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                // worker thread が panic 等で消えた。drop で完了。
                pending_handshakes.remove(i);
            }
        }
    }
}

/// DR-0013 §4 Phase A: 1 client に attach 復元用 redraw bytes を 1 つの
/// `TYPE_RAW_DATA` frame で送る。
///
/// `build_attach_redraw` で alt mode prepend + `state_formatted` を組み立てた
/// bytes を raw_data frame に詰めて enqueue する (= 通常 broadcast の生 byte
/// 経路と同じ frame type)。enqueue が overflow だった場合は
/// 当該 client_id を `overflow_ids` に積み、caller が drop する設計。
/// attach 直後の最初の redraw は [`send_initial_attach_redraw`] を使う。
pub(super) fn send_attach_redraw(
    ch: &ClientHandle,
    screen_state: &ScreenState,
    overflow_ids: &mut Vec<u64>,
) {
    let Some(payload) = attach_redraw_frame(screen_state) else {
        return;
    };
    match enqueue_for_client(ch, payload) {
        super::broadcast::EnqueueOutcome::Sent => {}
        // 書き込み失敗は disconnect の根拠にしない (= 理由は
        // `broadcast::handle_enqueue_outcome` の同 arm 参照)。attach 直後に
        // client が閉じていても、受信済み frame は受信側の EOF 経路で処理する。
        super::broadcast::EnqueueOutcome::SendFailed => {}
        super::broadcast::EnqueueOutcome::Overflow => overflow_ids.push(ch.id),
    }
}

/// attach 直後 (handshake の応答の後、または DEC sync の終了まで保留した後) の最初の
/// redraw を積む。handshake の応答と 1 組として扱い、queue の上限の判定は外す (理由は
/// [`super::broadcast::enqueue_ignoring_limit`])。
pub(super) fn send_initial_attach_redraw(ch: &ClientHandle, screen_state: &ScreenState) {
    if let Some(payload) = attach_redraw_frame(screen_state) {
        super::broadcast::enqueue_ignoring_limit(ch, payload);
    }
}

fn attach_redraw_frame(screen_state: &ScreenState) -> Option<SharedBytes> {
    // pristine state なら `bytes` は空 Vec (= 空 session への attach で外側端末の
    // 画面を clear しない対策、`build_attach_redraw` 参照)。frame 自体は
    // 既存 client / test の「handshake 直後に必ず raw_data frame が 1 つ来る」契約を
    // 維持するため empty payload で送る。client 側は empty payload を stdout に書いても
    // 何も起きない (= 自然な no-op)、外側 shell の画面 history が clear されない。
    let bytes = build_attach_redraw(screen_state);
    let mut frame_bytes = Vec::new();
    Frame::raw_data(bytes).encode_to(&mut frame_bytes).ok()?;
    Some(Arc::new(frame_bytes))
}

/// `OwnedFd` を `std::os::unix::net::UnixStream` に変換する。
///
/// `UnixStream::from(OwnedFd)` は `From` impl が存在するが、明示的な
/// hyoui 内 helper を経由することで「ここで所有権が移る」点を可視化する。
pub(super) fn unix_stream_from_owned_fd(fd: OwnedFd) -> UnixStream {
    UnixStream::from(fd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Mode;

    fn req_with(caps: Vec<String>, token: Option<String>) -> HandshakeRequest {
        HandshakeRequest {
            caps,
            mode: Mode::Rw,
            exclusive: false,
            detach_others: false,
            token,
        }
    }

    /// caps が `MAX_CAPS_COUNT` 以下なら通過。
    #[test]
    fn handshake_accepts_caps_at_max_count() {
        let caps: Vec<String> = (0..MAX_CAPS_COUNT).map(|i| format!("c{i}")).collect();
        validate_handshake_lengths(&req_with(caps, None)).expect("must accept");
    }

    /// caps の要素数が `MAX_CAPS_COUNT` を超えると reject。
    #[test]
    fn handshake_rejects_too_many_caps() {
        let caps: Vec<String> = (0..=MAX_CAPS_COUNT).map(|i| format!("c{i}")).collect();
        let err =
            validate_handshake_lengths(&req_with(caps, None)).expect_err("must reject excess caps");
        assert!(err.contains("MAX_CAPS_COUNT"), "reason was: {err}");
    }

    /// cap 1 個の byte 長が `MAX_CAP_LEN` を超えると reject。
    #[test]
    fn handshake_rejects_long_cap_string() {
        let long_cap = "x".repeat(MAX_CAP_LEN + 1);
        let err = validate_handshake_lengths(&req_with(vec![long_cap], None))
            .expect_err("must reject long cap");
        assert!(err.contains("MAX_CAP_LEN"), "reason was: {err}");
    }

    /// token が `MAX_TOKEN_LEN` 以下なら通過。
    #[test]
    fn handshake_accepts_token_at_max_len() {
        let tok = "a".repeat(MAX_TOKEN_LEN);
        validate_handshake_lengths(&req_with(Vec::new(), Some(tok))).expect("must accept");
    }

    /// token の byte 長が `MAX_TOKEN_LEN` を超えると reject。
    #[test]
    fn handshake_rejects_long_token() {
        let long_tok = "a".repeat(MAX_TOKEN_LEN + 1);
        let err = validate_handshake_lengths(&req_with(Vec::new(), Some(long_tok)))
            .expect_err("must reject long token");
        assert!(err.contains("MAX_TOKEN_LEN"), "reason was: {err}");
    }

    /// token = None は token 長検査をスキップ (= 通過)。
    #[test]
    fn handshake_accepts_no_token() {
        validate_handshake_lengths(&req_with(Vec::new(), None)).expect("must accept");
    }

    // ===== DR-0020 §4: pending handshake との race =====

    /// 完了済 stage を内包した `PendingHandshake` を組み立てる test helper。
    ///
    /// daemon 側 socket (= stage に入れる stream) と client 側 peer socket を
    /// `UnixStream::pair` で作る。peer を返すのは drop による EPIPE を避けるため
    /// (= caller が生かしておく)。
    fn make_completed_pending(req: HandshakeRequest) -> (PendingHandshake, UnixStream) {
        let (daemon_stream, peer) = UnixStream::pair().expect("pair");
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<HandshakeStageOk, Error>>(1);
        tx.send(Ok((daemon_stream, req, Vec::new())))
            .expect("send stage");
        let worker = std::thread::spawn(|| {});
        (
            PendingHandshake {
                rx,
                started_at: Instant::now(),
                _worker: worker,
            },
            peer,
        )
    }

    /// 未完了 (= worker が handshake 処理中) の `PendingHandshake` を組み立てる。
    /// 返した tx を caller が保持している間は `TryRecvError::Empty` (= in-flight) になる。
    #[allow(clippy::type_complexity)]
    fn make_inflight_pending() -> (
        PendingHandshake,
        std::sync::mpsc::SyncSender<Result<HandshakeStageOk, Error>>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<HandshakeStageOk, Error>>(1);
        let worker = std::thread::spawn(|| {});
        (
            PendingHandshake {
                rx,
                started_at: Instant::now(),
                _worker: worker,
            },
            tx,
        )
    }

    /// `process_pending_handshakes` を test 用の最小 state 一式で呼ぶ。
    fn run_process(
        pending: &mut Vec<PendingHandshake>,
        clients: &mut Vec<ClientHandle>,
    ) -> SessionState {
        let config = DaemonConfig::new(
            "t",
            std::path::PathBuf::from("/tmp/t.sock"),
            vec!["cmd".into()],
        );
        let mut next_client_id = 1u64;
        let mut state = SessionState::default();
        let mut daemon_state = DaemonState::default();
        let mut overflow_ids = Vec::new();
        let screen_state = ScreenState::new(24, 80, 100);
        let mut pending_redraws = Vec::new();
        let mut closing = Vec::new();
        process_pending_handshakes(
            pending,
            &config,
            &mut next_client_id,
            clients,
            &mut state,
            &mut daemon_state,
            &mut overflow_ids,
            &screen_state,
            &mut pending_redraws,
            &mut closing,
        );
        state
    }

    #[test]
    fn handshake_response_reports_session_child_stopped_snapshot() {
        // attach client が追加 round-trip 無しで再 attach resume を判断できるよう、daemon の
        // SessionState と同じ stopped snapshot を handshake response に載せる。
        let request = HandshakeRequest {
            caps: Vec::new(),
            mode: Mode::Rw,
            exclusive: false,
            detach_others: false,
            token: None,
        };
        let (pending, mut peer) = make_completed_pending(request);
        let stage = pending.rx.recv().expect("stage result").expect("stage");
        let config = DaemonConfig::new(
            "t",
            std::path::PathBuf::from("/tmp/t.sock"),
            vec!["cmd".into()],
        );
        let Ok(accepted) = finalize_accepted_client(
            stage,
            &config,
            1,
            &[],
            0,
            true,
            ScreenWindowSize { rows: 24, cols: 80 },
        ) else {
            panic!("finalize stopped handshake");
        };
        // response は送信 queue に積まれる (DR-0037 段階 4)。serve loop の代わりに書き出す。
        assert_eq!(
            accepted.handle.flush_send(),
            super::super::broadcast::WriteProgress::Drained
        );

        let frame = Frame::decode_from(&mut peer).expect("decode handshake response frame");
        let response =
            ControlMessage::decode_from(frame.body.as_slice()).expect("decode handshake response");
        match response {
            ControlMessage::HandshakeResponse(response) => assert!(response.child_stopped),
            other => panic!("expected handshake.response, got {other:?}"),
        }
        drop(accepted);
    }

    /// DR-0044: handshake.response は接続時点の画面寸法 (`window-size`) を載せる。値は
    /// daemon の screen state の寸法 (= daemon が PTY に最後に設定した寸法) で、直後に
    /// 積む attach 復元 redraw と同じ grid を指す。leader でない client (ここでは ro) が
    /// 自分の grid を最初から PTY に合わせるための値なので、mode に関わらず載る。
    /// 既定の 80x24 と区別できる寸法 (101x33) の screen state で配線を確かめる。
    #[test]
    fn handshake_response_reports_screen_window_size() {
        let request = HandshakeRequest {
            caps: Vec::new(),
            mode: Mode::Ro,
            exclusive: false,
            detach_others: false,
            token: None,
        };
        let (pending, mut peer) = make_completed_pending(request);
        let mut pending = vec![pending];
        let mut clients = Vec::new();
        let config = DaemonConfig::new(
            "t",
            std::path::PathBuf::from("/tmp/t.sock"),
            vec!["cmd".into()],
        );
        let mut next_client_id = 1u64;
        let mut state = SessionState::default();
        let mut daemon_state = DaemonState::default();
        let mut overflow_ids = Vec::new();
        let screen_state = ScreenState::new(33, 101, 100);
        let mut pending_redraws = Vec::new();
        let mut closing = Vec::new();
        process_pending_handshakes(
            &mut pending,
            &config,
            &mut next_client_id,
            &mut clients,
            &mut state,
            &mut daemon_state,
            &mut overflow_ids,
            &screen_state,
            &mut pending_redraws,
            &mut closing,
        );
        assert_eq!(clients.len(), 1, "handshake must complete");
        assert_eq!(
            clients[0].flush_send(),
            super::super::broadcast::WriteProgress::Drained
        );
        let frame = Frame::decode_from(&mut peer).expect("decode handshake response frame");
        match ControlMessage::decode_from(frame.body.as_slice()).expect("decode") {
            ControlMessage::HandshakeResponse(response) => assert_eq!(
                response.window_size,
                Some(ScreenWindowSize {
                    rows: 33,
                    cols: 101
                })
            ),
            other => panic!("expected handshake.response, got {other:?}"),
        }
    }

    /// regression: `--exclusive` の占有判定は確立済 `clients` だけで
    /// なく **同一周回で観測可能な in-flight handshake (= pending)** も含めて原子的に
    /// 行う。pending は mode 未確定のため安全側 (= 拒否) に倒す。
    /// (semantics: exclusive = attach 時点のスナップショット判定。成立後の継続的な
    /// 占有保証はしない = それは lock の領域)
    #[test]
    fn exclusive_denied_when_pending_handshake_in_flight() {
        let req = HandshakeRequest {
            caps: Vec::new(),
            mode: Mode::Rw,
            exclusive: true,
            detach_others: false,
            token: None,
        };

        // (a) in-flight pending が居る → exclusive は拒否され client は push されない。
        let (excl, _peer) = make_completed_pending(req.clone());
        let (inflight, _tx_keep) = make_inflight_pending();
        let mut pending = vec![excl, inflight];
        let mut clients: Vec<ClientHandle> = Vec::new();
        let _ = run_process(&mut pending, &mut clients);
        assert!(
            clients.is_empty(),
            "pending handshake が観測可能な間は exclusive を素通りさせない"
        );
        assert_eq!(
            pending.len(),
            1,
            "in-flight pending 自体は exclusive 拒否で消えない (= timeout / 完了で別途処理)"
        );

        // (b) 対照: pending が居なければ同じ exclusive 要求は成立する
        //     (= (a) の拒否理由が pending であることの裏取り)。
        let (excl_alone, _peer2) = make_completed_pending(req);
        let mut pending = vec![excl_alone];
        let mut clients: Vec<ClientHandle> = Vec::new();
        let _ = run_process(&mut pending, &mut clients);
        assert_eq!(
            clients.len(),
            1,
            "pending が無ければ exclusive attach は成立する"
        );
        assert!(pending.is_empty());
    }

    /// regression: `--detach-others` の奪取対象は確立済 client だけで
    /// なく in-flight handshake (= pending) も含む。成立しかけの接続が奪取をすり抜けて
    /// 生き残らない。
    #[test]
    fn detach_others_cancels_pending_handshakes() {
        let req = HandshakeRequest {
            caps: Vec::new(),
            mode: Mode::Rw,
            exclusive: false,
            detach_others: true,
            token: None,
        };
        let (stealer, _peer) = make_completed_pending(req);
        let (inflight, _tx_keep) = make_inflight_pending();
        let mut pending = vec![stealer, inflight];
        let mut clients: Vec<ClientHandle> = Vec::new();
        let _ = run_process(&mut pending, &mut clients);

        assert_eq!(clients.len(), 1, "奪取側 client は成立する");
        assert!(
            pending.is_empty(),
            "--detach-others は in-flight pending もキャンセルする (= 奪取のすり抜け防止)"
        );
    }

    /// 確立済 client を直接組み立てる test helper。
    fn established_client(id: u64, mode: Mode) -> ClientHandle {
        // 送信 queue は socket に書かないので、相手側は drop してよい。
        let (_a, b) = UnixStream::pair().expect("pair");
        ClientHandle::new(id, mode, matches!(mode, Mode::Rw), Vec::new(), b, 1 << 20)
            .expect("client handle")
    }

    /// regression: Ro 観察者の `--detach-others` は handshake 段で
    /// 拒否され、既存 client は drop されない。
    #[test]
    fn detach_others_denied_for_ro_client() {
        let req = HandshakeRequest {
            caps: Vec::new(),
            mode: Mode::Ro,
            exclusive: false,
            detach_others: true,
            token: None,
        };
        let (ro_stealer, _peer) = make_completed_pending(req);
        let mut pending = vec![ro_stealer];
        let mut clients = vec![established_client(10, Mode::Rw)];
        let _ = run_process(&mut pending, &mut clients);

        assert_eq!(
            clients.len(),
            1,
            "ro の --detach-others は拒否され、既存 rw client は drop されない"
        );
        assert_eq!(clients[0].id, 10, "既存 client がそのまま残る");
        assert!(pending.is_empty(), "拒否された handshake は drop で完了");
    }

    /// regression: `--exclusive --detach-others` 併用 =
    /// 「排他的に乗っ取る」(= 奪取 → 占有の順)。既存 rw client が居ても exclusive
    /// 判定で拒否されず、奪取が成立して既存 client が drop される。
    #[test]
    fn exclusive_with_detach_others_steals_instead_of_denying() {
        let req = HandshakeRequest {
            caps: Vec::new(),
            mode: Mode::Rw,
            exclusive: true,
            detach_others: true,
            token: None,
        };
        let (combo, _peer) = make_completed_pending(req);
        let mut pending = vec![combo];
        let mut clients = vec![established_client(10, Mode::Rw)];
        let _ = run_process(&mut pending, &mut clients);

        assert_eq!(
            clients.len(),
            1,
            "併用は exclusive 拒否でなく奪取が成立する (= 奪取 → 占有の順)"
        );
        assert_ne!(
            clients[0].id, 10,
            "既存 client は奪取で drop され、新 client が残る"
        );
        assert!(clients[0].leader, "奪取側が leader を取る");
    }
}

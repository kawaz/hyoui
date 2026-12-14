//! DR-0028 §3 / DR-0044: upgrade の後も、session の寸法は upgrade 前に leader が resize した
//! 寸法のまま見える。
//!
//! upgrade (self-exec) は PTY master fd を引き継ぎ、新しい daemon が screen state を作り直す。
//! PTY の寸法は kernel が PTY に持っているので exec を跨いでも変わらないが、screen state の
//! 寸法を引き継ぎの値 (旧 daemon の起動時の寸法) で作ると、upgrade 直後は次の resize まで
//! 次の 3 つが食い違う:
//!
//! - handshake.response の `window-size` (= web の非 leader が grid を決める値)
//! - `screen.snapshot` の `window-size`
//! - 子から見た端末の寸法 (= 子が出力を組む寸法)
//!
//! 前 2 つは daemon の screen state、最後は PTY の実寸から来る。非 leader は handshake の値で
//! grid を作り、子は実寸で出力を組むので、食い違うと非 leader の画面が崩れる。既存の session を
//! 新しい版にする手段が `hyoui upgrade` なので、この食い違いは upgrade の直後に必ず踏む。
//!
//! 起動時の 80x24 と区別できる 120x40 に resize してから upgrade し、3 つが 120x40 で揃う
//! ことを見る。

mod common;

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use common::session_dir::SessionDir;
use hyoui::protocol::messages::{
    Resize, ScreenWindowSize, SnapshotComponent, StateSnapshotRequest, UpgradeRequest,
};
use hyoui::protocol::{
    ControlMessage, Frame, HandshakeRequest, HandshakeResponse, MVP_CAPS, Mode, TYPE_CBOR_CONTROL,
    TYPE_RAW_DATA,
};

fn hyoui_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hyoui"))
}

/// `HYOUI_STATE_DIR=<root>` の `hyoui` (場所を決める他の env は外す)。
fn in_root(root: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(hyoui_bin());
    c.args(args)
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("HYOUI_SESSION_ID")
        .env_remove("HYOUI_LOCK_TOKEN")
        .env("HYOUI_STATE_DIR", root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

fn output(mut c: Command) -> Output {
    // daemon は起動時の stderr を ready まで使うので、`--detached` を pipe で待たず file に
    // 逃がしてから読む。
    let dir = tempfile::tempdir().expect("stderr dir");
    let path = dir.path().join("stderr");
    c.stderr(std::fs::File::create(&path).expect("stderr file"));
    let mut out = c.output().expect("spawn hyoui");
    out.stderr = std::fs::read(&path).unwrap_or_default();
    out
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn send(s: &mut UnixStream, msg: ControlMessage) {
    Frame::cbor_control(msg.encode_to_vec().expect("encode"))
        .encode_to(s)
        .expect("send control frame");
    s.flush().expect("flush");
}

/// rw で attach し、handshake の応答を返す (attach 復元の redraw 等は呼び出し側が読む)。
fn attach(sock: &Path) -> (UnixStream, HandshakeResponse) {
    // 長い socket path でも届く口で繋ぐ (DR-0041 決定 5)。
    let mut s = hyoui::sys::socket::connect_stream(sock).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    send(
        &mut s,
        ControlMessage::HandshakeRequest(HandshakeRequest {
            caps: MVP_CAPS.iter().map(|c| (*c).to_string()).collect(),
            mode: Mode::Rw,
            exclusive: false,
            detach_others: false,
            token: None,
        }),
    );
    let f = Frame::decode_from(&mut s).expect("handshake response frame");
    match ControlMessage::decode_from(f.body.as_slice()).expect("decode response") {
        ControlMessage::HandshakeResponse(r) => (s, r),
        other => panic!("expected handshake.response, got {other:?}"),
    }
}

/// 条件を満たす control message が来るまで読む (raw data / raw ack は読み飛ばす)。
fn wait_control(
    s: &mut UnixStream,
    mut pick: impl FnMut(&ControlMessage) -> bool,
) -> ControlMessage {
    loop {
        let f = Frame::decode_from(s).expect("frame");
        if f.ty != TYPE_CBOR_CONTROL {
            continue;
        }
        let msg = ControlMessage::decode_from(f.body.as_slice()).expect("decode");
        if pick(&msg) {
            return msg;
        }
    }
}

/// 子の出力に `needle` が出るまで raw data を読む。
fn wait_output(s: &mut UnixStream, needle: &[u8]) {
    let mut got = Vec::new();
    while !got.windows(needle.len()).any(|w| w == needle) {
        let f = Frame::decode_from(s).unwrap_or_else(|e| {
            panic!("waiting for {:?}: {e} (got {:?})", text(needle), text(&got))
        });
        if f.ty == TYPE_RAW_DATA {
            got.extend(f.body);
        }
    }
}

/// daemon が閉じるまで読み捨てる (upgrade の exec で socket が閉じる)。
fn read_until_eof(s: &mut UnixStream) {
    while Frame::decode_from(s).is_ok() {}
}

#[test]
fn upgrade_keeps_the_size_the_leader_resized_to() {
    let root = SessionDir::new("hyoui-upgrade-size-");
    let sid = hyoui::cli::new_session_id();
    let sid_arg = format!("--session-id={sid}");
    // 1 行読むたびに、子から見た端末の寸法 (`stty size` = "rows cols") を印付きで出す。
    let script = "while read x; do echo \"SIZE=$(stty size)=\"; done";
    let out = output(in_root(
        root.path(),
        &[
            "run",
            "--detached",
            "--pty-stdin",
            &sid_arg,
            "--",
            "/bin/sh",
            "-c",
            script,
        ],
    ));
    assert!(out.status.success(), "run: {}", text(&out.stderr));
    let sock = root.path().join("sessions").join(format!("{sid}.sock"));

    // leader として 120x40 に resize し、resize.notify で適用を見届ける。
    let (mut leader, first) = attach(&sock);
    assert!(first.leader);
    send(
        &mut leader,
        ControlMessage::Resize(Resize {
            cols: 120,
            rows: 40,
        }),
    );
    match wait_control(&mut leader, |m| {
        matches!(m, ControlMessage::ResizeNotify(_))
    }) {
        ControlMessage::ResizeNotify(n) => assert_eq!((n.cols, n.rows), (120, 40)),
        _ => unreachable!(),
    }

    send(
        &mut leader,
        ControlMessage::UpgradeRequest(UpgradeRequest { binary_path: None }),
    );
    read_until_eof(&mut leader);

    // exec の間は listener の backlog が接続を受ける (DR-0028 詳細裁定) ので、そのまま繋ぐ。
    // 応答するのは exec 後の新しい daemon (旧 daemon は upgrade.request の受理後に接続を
    // 閉じ終えている)。
    let (mut after, response) = attach(&sock);

    // 1. handshake の寸法
    assert_eq!(
        response.window_size,
        Some(ScreenWindowSize {
            rows: 40,
            cols: 120
        }),
        "handshake.response の window-size が upgrade 前の resize を失っている"
    );

    // 2. snapshot の寸法
    send(
        &mut after,
        ControlMessage::StateSnapshotRequest(StateSnapshotRequest {
            include: vec![SnapshotComponent::WindowSize],
            serial: None,
        }),
    );
    match wait_control(&mut after, |m| {
        matches!(m, ControlMessage::StateSnapshotResponse(_))
    }) {
        ControlMessage::StateSnapshotResponse(r) => assert_eq!(
            r.window_size,
            Some(ScreenWindowSize {
                rows: 40,
                cols: 120
            }),
            "snapshot の window-size が upgrade 前の resize を失っている"
        ),
        _ => unreachable!(),
    }

    // 3. 子から見た寸法 (この接続は resize を送っていないので、PTY は upgrade 前のまま)
    Frame::raw_data(b"x\n".to_vec())
        .encode_to(&mut after)
        .expect("send input");
    after.flush().expect("flush");
    wait_output(&mut after, b"SIZE=40 120=");

    let out = output(in_root(
        root.path(),
        &["kill", &sid, "--signal=KILL", "--wait"],
    ));
    assert!(out.status.success(), "kill: {}", text(&out.stderr));
}

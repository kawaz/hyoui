//! 深いディレクトリに置く、ファイル名の長い socket パスにも、hyoui の bind と connect の両方が
//! 届く (DR-0041 決定 5)。
//!
//! bind / connect がどの経路で届くかは sockat に委ねる (経路の正本は sockat の文書)。どの経路でも
//! fork せず、繋ぐ側が読む daemon の pid は listen したプロセス (= この test process) の pid に
//! なり、プロセスの cwd は変わらない。
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;

use hyoui::sys::UnixSock;
use hyoui::sys::socket::{connect_no_wait, connect_stream, peer_pid};

/// socket のファイル名の長さ。深いディレクトリに置くので元のパスは `sun_path` に収まらず、
/// sockat の長いパスの経路を通る。bind が届く範囲に入れる (届く範囲の正本は sockat の文書):
/// - macOS: 240 バイト (bind は socket のファイルを指す symlink を通り、ファイル名の長さに
///   上限が無い)
/// - Linux: 70 バイト。seccomp の filter が掛かった環境 (docker の既定) では bind はスレッドを
///   使えず、B・D・E を通す綴りだけで届く。その綴りの長さは pid・fd・uid の桁で変わるので
///   (docker の既定の seccomp で 79 バイトまで届くと実測)、桁が増えても届く長さにする
#[cfg(target_os = "macos")]
const NAME_LEN: usize = 240;
#[cfg(target_os = "linux")]
const NAME_LEN: usize = 70;

/// 0700 の深い dir と、そこに置く [`NAME_LEN`] バイトのファイル名の socket パスを作る。
fn long_file_name_path() -> (tempfile::TempDir, PathBuf) {
    let base = tempfile::TempDir::new().expect("tempdir");
    let deep = base.path().join("d".repeat(40));
    std::fs::create_dir_all(&deep).expect("mkdir");
    std::fs::set_permissions(&deep, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let path = deep.join(format!("{}.sock", "f".repeat(NAME_LEN - ".sock".len())));
    assert_eq!(path.file_name().expect("name").len(), NAME_LEN);
    (base, path)
}

#[test]
fn a_long_file_name_in_a_deep_directory_is_bound_and_connected() {
    let (_base, path) = long_file_name_path();
    let cwd_before = std::env::current_dir().expect("cwd");

    let server = UnixSock::listen(&path).expect("listen binds the long file name");
    let mode = std::fs::symlink_metadata(&path)
        .expect("the socket file is at the full path")
        .mode()
        & 0o777;
    assert_eq!(
        mode & 0o077,
        0,
        "umask 077 applies on the route that binds: {mode:o}"
    );

    let mut client = connect_stream(&path).expect("hyoui's connect reaches the path");
    assert_eq!(
        peer_pid(&client).expect("peer pid"),
        std::process::id(),
        "the daemon pid a client reads is that of the process that listened"
    );
    let accepted = server.accept().expect("accept");
    client.write_all(b"x").expect("write");
    let mut accepted = std::os::unix::net::UnixStream::from(accepted);
    let mut buf = [0u8; 1];
    accepted.read_exact(&mut buf).expect("read");
    assert_eq!(&buf, b"x");

    let _no_wait = connect_no_wait(&path).expect("connect_no_wait reaches the path");
    assert_eq!(
        std::env::current_dir().expect("cwd"),
        cwd_before,
        "the process cwd stays"
    );

    drop(server);
    assert!(!path.exists(), "Drop unlinks the socket file");
}

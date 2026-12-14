//! プロセスの stop/run 状態を kernel から直接読む (= `waitpid` に依存しない観測)。
//!
//! `waitpid(WCONTINUED)` は macOS では **子が自分で自分を止めた場合に continued を
//! 一切報告しない** (実測 2026-07-29、下記マトリクス)。そのため「子が resume したか」
//! を waitpid だけで判定すると、self-stop した子については永久に stopped 扱いのまま
//! になる。本 module は kernel の process state を直接読むことでこの穴を塞ぐ。
//!
//! | 子の止まり方 | CONT の送り主 | `waitpid(WCONTINUED)` の報告 |
//! |---|---|---|
//! | 外部から `kill -TSTP <pid>` | daemon / 外部どちら経由でも | 報告される |
//! | 子自身が `kill -STOP $$` | daemon 経由 (= DR-0030 の resume) | **報告されない** |
//! | 子自身が `kill -STOP $$` | 外部 `kill -CONT <pid>` | **報告されない** |

/// `pid` が停止中 (= macOS `SSTOP` / Linux stat の `T`) なら `Some(true)`、
/// 走行中なら `Some(false)`。取得できなければ `None` (= 判定を保留させる)。
pub fn is_stopped(pid: i32) -> Option<bool> {
    imp::is_stopped(pid)
}

/// 自プロセスの制御端末として開けるパス (DR-0042 決定 4、attach client の入力端末)。
///
/// 制御端末が無い、または kernel から実体を引けなければ `None` (= どちらかは区別しない。
/// 制御端末の有無は呼び出し側が `/dev/tty` の open で先に判定し、有るのに `None` なら
/// エラーにする、DR-0042 決定 6)。macOS の `/dev/tty` は `poll(2)` に `POLLNVAL` を返し
/// (実測 2026-10-06、PTY を制御端末に持つプロセスで `open("/dev/tty")` した fd を poll すると
/// revents = 0x20)、poll で入力を待つ attach client の入力端末にできない。そこで kernel が
/// 持つ制御端末の device 番号 (`proc_bsdinfo.e_tdev`) を `devname(3)` で実体のパス
/// (`/dev/ttys005` 等) に直して返す。Linux の `/dev/tty` は poll できるのでそのまま返す。
pub fn controlling_tty_path() -> Option<std::path::PathBuf> {
    imp::controlling_tty_path()
}

#[cfg(target_os = "macos")]
mod imp {
    pub(super) fn controlling_tty_path() -> Option<std::path::PathBuf> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: info は生存中のローカルで、size ちょうどの領域を渡している。自分の pid。
        let n = unsafe {
            libc::proc_pidinfo(
                std::process::id() as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast::<libc::c_void>(),
                size,
            )
        };
        // 制御端末が無いと e_tdev は NODEV (= -1)。
        if n != size || info.e_tdev == u32::MAX {
            return None;
        }
        // SAFETY: devname は static buffer への ptr か NULL を返す。NUL 終端の C 文字列として
        // 直ちに複製し、ptr は保持しない (= 次の呼び出しで上書きされる buffer を残さない)。
        let name = unsafe { libc::devname(info.e_tdev as libc::dev_t, libc::S_IFCHR) };
        if name.is_null() {
            return None;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_str().ok()?;
        // 見つからない時の devname は "??" を返す。
        if name.is_empty() || name.starts_with('?') {
            return None;
        }
        Some(std::path::Path::new("/dev").join(name))
    }

    pub(super) fn is_stopped(pid: i32) -> Option<bool> {
        // `proc_pidinfo(PROC_PIDTBSDINFO)` は read-only。対象が自分の子なので
        // 権限も要らない。`pbi_status` が SSTOP なら停止中。
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: info は生存中のローカルで、size ちょうどの領域を渡している。
        let n = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast::<libc::c_void>(),
                size,
            )
        };
        if n != size {
            return None;
        }
        Some(info.pbi_status == libc::SSTOP)
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub(super) fn controlling_tty_path() -> Option<std::path::PathBuf> {
        // Linux の /dev/tty は poll できる。開けるか (= 制御端末があるか) は開く側が判定する。
        Some(std::path::PathBuf::from("/dev/tty"))
    }

    pub(super) fn is_stopped(pid: i32) -> Option<bool> {
        // /proc/<pid>/stat の 3 番目のフィールドが state。comm は括弧で囲まれ空白を
        // 含みうるので、最後の `)` 以降を見る。
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = stat.rsplit_once(')')?.1;
        let state = rest.split_whitespace().next()?;
        Some(state == "T")
    }
}

/// 子 `pid` に、まだ回収されていない停止の報告があるか (= `waitpid(WUNTRACED)` が次に
/// `Stopped` を返す状態か) を、報告を消費せずに確かめる。待たない (`WNOHANG`)。
///
/// `WNOWAIT` で覗くだけなので、停止の報告も終了の報告も wait queue に残る。後続の
/// `waitpid` がそのまま観測できる (= 確認のために子の終了の報告を取ってしまい、本来の
/// 回収者が ECHILD で子を見失うことが起きない)。`WEXITED` を指定しないので、終わった子は
/// 「停止の報告なし」として扱う。nix の `waitid` は macOS で未提供のため libc を直接使う。
pub fn has_unreaped_stop(pid: i32) -> bool {
    // SAFETY: siginfo_t は全ビット 0 が有効な POD。waitid は有効な out ポインタに書くだけ。
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // WNOHANG で該当する報告が無い時も 0 を返し、info は 0 のまま残る (CLD_STOPPED は 0 で
    // ない)。対象は P_PID で `pid` に絞っているので si_code だけを見る (si_pid は Linux の
    // libc では unsafe な accessor で、見なくても判定は変わらない)。
    rc == 0 && info.si_code == libc::CLD_STOPPED
}

/// 子 `pid` が exit するまで block して待つ。`WNOWAIT` なので reap せず zombie の
/// まま残す (= 後続の `waitpid` が exit を観測できる)。nix の `waitid` は macOS で
/// 未提供のため libc を直接使う。test が「時間に依存せず zombie を作る」ための道具。
#[cfg(test)]
pub fn wait_exit_nowait(pid: i32) -> std::io::Result<()> {
    // SAFETY: siginfo_t は全ビット 0 が有効な POD。waitid は有効な out ポインタに書くだけ。
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// 子 `pid` が停止するか終わるまで block して待ち、`si_code` (`CLD_STOPPED` /
/// `CLD_EXITED` / `CLD_KILLED` 等) を返す。`WNOWAIT` なので停止・終了の報告を消費せず、
/// 後続の `waitpid(WUNTRACED)` がそのまま観測できる。test が「signal を送ってから止まる
/// までの時間」に合否を預けずに子の停止を待つための道具 (停止の完了は負荷で大きく遅れる)。
#[cfg(test)]
pub fn wait_stopped_nowait(pid: i32) -> std::io::Result<libc::c_int> {
    // SAFETY: siginfo_t は全ビット 0 が有効な POD。waitid は有効な out ポインタに書くだけ。
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WSTOPPED | libc::WEXITED | libc::WNOWAIT,
        )
    };
    if rc == 0 {
        Ok(info.si_code)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `wait_stopped_nowait` は停止を待って `CLD_STOPPED` を返し、報告を消費しない
    /// (= 直後の `waitpid(WNOHANG | WUNTRACED)` も Stopped を観測できる)。
    #[test]
    fn wait_stopped_nowait_leaves_stop_report() {
        use nix::sys::signal::{Signal, kill};
        use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
        use nix::unistd::Pid;

        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = Pid::from_raw(child.id() as i32);
        kill(pid, Signal::SIGSTOP).expect("SIGSTOP");
        let code = wait_stopped_nowait(pid.as_raw()).expect("waitid");
        let after = waitpid(pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(code, libc::CLD_STOPPED);
        assert!(
            matches!(after, Ok(WaitStatus::Stopped(_, Signal::SIGSTOP))),
            "WNOWAIT なので停止の報告は残るはず: {after:?}"
        );
    }

    /// 自プロセスは走行中なので `Some(false)`。
    #[test]
    fn self_is_not_stopped() {
        assert_eq!(is_stopped(std::process::id() as i32), Some(false));
    }

    /// 存在しない pid は `None` (= 判定不能)。
    #[test]
    fn unknown_pid_is_none() {
        assert_eq!(is_stopped(i32::MAX), None);
    }
}

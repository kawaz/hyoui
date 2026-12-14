# 孫プロセスの orphan 化検出と対処

> Status: Active
> Date: 2026-05-27
> Related: [DR-0003](../decisions/DR-0003-rust-only-and-forkpty-login_tty.md) (forkpty + login_tty)

## 症状

- session が終わった (`hyoui list` から消えた) のに、その session の下で起こしたプロセス (= 子の更に子、孫プロセス) が残っている
- `ps -ef --forest` (Linux) / `ps -ef` + `pstree` (macOS) で、親 PID が 1 になったプロセスが見つかる

## どこまで hyoui が止めるか

子は PTY の上で自分の session と process group を持って起動する ([DR-0003](../decisions/DR-0003-rust-only-and-forkpty-login_tty.md))。hyoui が孫に届くかは、session の終わり方と、孫がその process group に居るかで決まる。

| 終わり方 | 子の process group に居る孫 | process group を出た孫 (`setsid` 等) |
|---|---|---|
| `hyoui kill` / daemon が SIGTERM・SIGINT を受けた | process group 全体に SIGTERM、待っても終わらなければ SIGKILL が届き、止まる | 届かない |
| 子が自分で終わった | daemon は子を回収するだけで signal を送らない。daemon が PTY を閉じた時の hangup で SIGHUP が届き、多くは止まる。**SIGHUP を無視するもの (`nohup` 等) は残る** | 届かない |
| daemon が SIGKILL で殺された / abort した | daemon の後始末は走らない。PTY の hangup の SIGHUP だけが届く | 届かない |

上の表の「残る」「届かない」場合は、macOS で `sh -c` の下の `sleep` を使って確かめた (`nohup` を付けた孫と `setsid` した孫が残り、それ以外は止まった)。Linux では未検証。

job control が有効な対話 shell (`bash -i` 等) で `&` を付けて起こした job は、shell が別の process group に置くので「process group を出た孫」に当たる。shell が SIGHUP を受けた時に job へ SIGHUP を回すかは shell の設定による。

## 切り分け

1. session が動いている間に、子の PID と process group を見る:
   ```bash
   hyoui status <session>      # child-pid: <pid> pgid=<pgid>
   ```
2. **同じ process group に居るプロセス** (= `hyoui kill` で止まる範囲) を列挙する:
   ```bash
   ps -e -o pid,pgid,ppid,args | awk -v g=<pgid> '$2 == g'
   ```
3. **残ったプロセス**を探す:
   ```bash
   # ppid=1 で、session の下で起こしたらしいものを列挙
   ps -e -o pid,ppid,pgid,args | awk '$2 == 1 && /<command-name>/'
   ```
   pgid が元の子の pgid と同じなら「同じ process group に居たが、子が自分で終わった時に SIGHUP を無視して残った」もの。違えば `setsid` 等で process group を出たもの

## 対処

1. **残ったプロセスを止める** (session には関係なく止められる):
   ```bash
   kill <orphan_pid>            # SIGTERM (graceful)
   kill -KILL <orphan_pid>      # 止まらなければ SIGKILL
   ```
2. **`hyoui kill` で止まるはずのものが残った**: 同じ process group に居て SIGKILL まで届いたはずのプロセスが残ったなら bug。再現手順を添えて issue を起票する

## 予防

- 孫を残したくない session は、子に自分で終わらせず `hyoui kill <session>` で終わらせる (process group 全体に届く)
- session の下で `setsid` / `nohup` / 独自の `daemon()` を使うと、その孫は hyoui の制御から外れる。外したくないなら使わない

## 関連

- [DR-0003](../decisions/DR-0003-rust-only-and-forkpty-login_tty.md) — forkpty + login_tty で子を PTY の上に置く設計
- [DR-0009](../decisions/DR-0009-session-module-split.md) — daemon/session.rs の module 分割
- `crates/hyoui/src/daemon/session.rs` の `kill_pgrp` — process group への送り方 (子が daemon と同じ process group に居る時だけ子 1 つに送る)
- `crates/hyoui/src/daemon/session.rs` の `finalize_child` と `impl Drop for Session` — 終了時の SIGTERM → SIGKILL
- `crates/hyoui/src/daemon/session.rs` の test `session_drop_kills_grandchild_via_killpg` — 孫が process group ごと止まることを確かめる

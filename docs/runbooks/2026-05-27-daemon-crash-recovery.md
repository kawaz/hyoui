# daemon panic/abort からの復旧手順

> Status: Active
> Date: 2026-05-27
> Related: [DR-0043](../decisions/DR-0043-child-starts-with-default-signals.md) 決定 5 (core の上限)

## 症状

- daemon プロセスが消えている (= `ps -ef | grep '[h]youi run'` にその session の daemon が無い)
- `hyoui status <session>` が connect に失敗する (socket が残っていれば接続拒否、`hyoui list` が片付けた後なら「socket file が見つかりません」)
- attach していた client が切断されて終わる
- release build は `panic = "abort"` なので、panic した daemon は unwind せず abort する。core dump は既定で抑止している (daemon は起動時に自分の `RLIMIT_CORE` の soft を 0 にする)

## 切り分け

1. **socket が残っているか**を `hyoui list` で確認する (STATUS が stale / no-response か、一覧から消えたか。詳細は [stale socket の runbook](./2026-05-27-stale-socket-detection.md))
2. **daemon のログを読む**。daemon の stderr はログに向いているので、panic の文言はそこに残る:
   ```bash
   tail -n 50 "<状態の root>/sessions/logs/<session>.log"
   ```
   状態の root は `HYOUI_STATE_DIR`、無ければ `$XDG_STATE_HOME/hyoui` (絶対パスの時だけ)、無ければ `$HOME/.local/state/hyoui`
3. **どのように落ちたか**を OS のログから推測する:
   ```bash
   # macOS
   log show --last 1h --predicate 'process == "hyoui"' --info --debug
   # Linux
   journalctl --since "1 hour ago" | grep -i hyoui
   dmesg | grep -i 'hyoui\|oom'
   ```
   - SIGKILL: OOM-killer、利用者の `kill -9`、`launchd` / `systemd` による停止
   - SIGABRT: panic → abort (ログに panic の文言が残る)
   - SIGSEGV: unsafe 周辺の bug (sys / pty / socket の module を疑う)
4. **panic を再現して詳しく見る** (隔離した環境で):
   ```bash
   RUST_BACKTRACE=1 HYOUI_ALLOW_CORE=1 hyoui run --detached -- <cmd>
   # panic の経路を踏むと、backtrace がログに、core が OS の core の置き場に出る
   ulimit -c unlimited   # 呼び出し元の上限が 0 なら先に上げる
   ```
   - `HYOUI_ALLOW_CORE=1` (値は `1` だけを認める) は **debug 用の opt-in**。普段は設定しない (core にメモリ上の lock token や `HYOUI_LOCK_TOKEN` が書き出される)
   - `RUST_BACKTRACE` は daemon の環境に入れる (`hyoui run` を打つ shell で設定すれば daemon に届く)
   - release build は symbol を strip している (`Cargo.toml` の `strip = "symbols"`) ので、backtrace に関数名が出ない。関数名が要る時は、ソースから debug build (`cargo build`) した hyoui で再現する

## 対処

1. **残った socket を片付ける**:
   ```bash
   hyoui list
   ```
   lock が残っている socket は `hyoui list` が片付ける。stale と出る (lock が無い) socket は、daemon が居ないことを確かめてから手で消す ([stale socket の runbook](./2026-05-27-stale-socket-detection.md))
2. **子が残っていないか確かめる**。daemon が abort / SIGKILL で落ちた時は daemon の後始末 (process group への SIGTERM → SIGKILL) が走らない。子と同じ process group のプロセスには PTY の hangup で SIGHUP が届き多くは止まるが、SIGHUP を無視するものは残る ([orphan 化の runbook](./2026-05-27-child-orphan-detection.md))
3. **session を起こし直す**: 通常どおり `hyoui run --session-id=<id> -- <cmd>` (同じ id を使うなら、socket が片付いてから)
4. **client を attach し直す**: 切断された client は手で attach し直す
5. **ログを報告に添える**: panic が再現する時は、ログの panic の文言 (と `RUST_BACKTRACE=1` で取った backtrace) を添えて issue を起票する

## 予防

- **panic = abort と core の抑止は維持する** (security の trade-off):
  - core を抑止して、メモリ上の secret がディスクに書き出されるのを防ぐ
  - 代わりに panic の文言と backtrace はログで読む
  - core が要る時は `HYOUI_ALLOW_CORE=1` を隔離した環境でだけ使う
- 子が受け取る `RLIMIT_CORE` は呼び出し元の値のまま (daemon は自分の soft だけを下げ、子は exec の前に戻す。DR-0043 決定 5)
- daemon を起こす環境で `HYOUI_ALLOW_CORE` を export しない。`HYOUI_LOCK_TOKEN` も、要るプロセスにだけ渡す
- 送信 queue の上限: 読み遅れた client は、その client の送信 queue が 8 MiB を超える所で切断する。これは client 1 つの queue に対する判定で、daemon のメモリ全体の上限ではない (判定の外になる frame と、切断処理中の client が持つ queue は [backpressure の runbook](./2026-05-27-backpressure-disconnect.md) の「仕組み」)

## 関連

- [DR-0043](../decisions/DR-0043-child-starts-with-default-signals.md) 決定 5 — `RLIMIT_CORE` の soft を 0 にするのは daemon だけ
- `crates/hyoui/src/daemon/session.rs` の `core_dump_allowed_by_env` (`HYOUI_ALLOW_CORE` の解釈) と `Session::start` (core の上限を下げる所)
- `Cargo.toml` の `[profile.release]` の `panic = "abort"`
- [stale socket の runbook](./2026-05-27-stale-socket-detection.md) — socket の残骸の片付け

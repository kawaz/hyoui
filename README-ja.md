# hyoui

> [English](./README.md) | 日本語

[![CI](https://github.com/kawaz/hyoui/actions/workflows/ci.yml/badge.svg)](https://github.com/kawaz/hyoui/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/kawaz/hyoui?include_prereleases&sort=semver)](https://github.com/kawaz/hyoui/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](./LICENSE)

**hyoui** `/ˈhjoʊi/`（ヒョーイ・憑依）— `claude` / REPL / TUI を **外側から** CLI で
駆動する。prefix キーも in-band escape も無い、PTY 透過ラッパー。

任意のコマンドを PTY の中で起動し、内側からは透過的に振る舞いながら、
**外側から監視・自動操作するための足場**を提供する。

daemon は子 PTY を [`vt100`](https://docs.rs/vt100) ベースの screen emulator で
解釈し、**screen state の正本を持つ**。これによって attach 復元 (= alt screen
常駐 TUI の観戦も含む)、wait の現在 visible state に対する match、structured
snapshot などが安定して動作する ([DR-0013](./docs/decisions/DR-0013-screen-emulator-and-attach-stability.md))。

## Who is hyoui for?

「ターミナルの中で生活する」ツールではなく、「外側から駆動する」ツール。
以下に当てはまるなら多分使い所がある:

- **claude / Claude Code を CI やスクリプトから操りたい**:
  `tmux send-keys` の quoting 地獄に疲れた、`expect` script を書きたくない
- **長時間走る LLM / REPL / TUI セッションに attach し直したい**:
  夜走らせた `claude` セッションに朝スマホから ssh で繋ぎ直す、など
- **テスト・運用スクリプトから interactive command を expect 的に駆動したい**:
  入力注入と現在画面に対する出力待ちを CLI 一本でやりたい

逆に「`Ctrl-b` を押して画面を分割して人間が生活する」用途は tmux / zellij の仕事。
hyoui は **tmux の中で動かす** 想定。

## 何ができる

`hyoui run -- <cmd>` でコマンドを PTY 内で起動して daemon 化し、別プロセスから
`hyoui attach` / `hyoui list` / `hyoui kill` で操作する。`hyoui` 自身は子に対して
何も介入せず（in-band escape 一切なし）、入出力は完全透過。代わりに **CLI と web gateway
(`hyoui web`、HTTP API とブラウザの画面を出す) 経由で外側から制御** する。

主な用途:

- long-running な対話プロセス（例: `claude` / REPL / `ssh` / TUI app）を起動して、
  あとから何度でも attach / detach する。attach 時は daemon が screen state から
  画面を再描画するので、alt screen 常駐の TUI も画面崩壊なしで再現される
- CI / スクリプトから入力注入と出力待ちで自動操作する（`hyoui input` の
  `text:` / `key:` / `paste:` / `wait:` / `wait-idle:` spec、`hyoui wait`、
  `hyoui screen dump` / `screen snapshot`、`hyoui record`、`hyoui lock`）
- 複数 client で同じセッションを共有する（pair-programming、観戦、人手介入）

## Installation

### Pre-built binaries (GitHub Releases)

```bash
# 最新 release から自分の platform 用 binary を取得
# https://github.com/kawaz/hyoui/releases/latest
```

Linux x86_64 / aarch64, macOS Intel / Apple Silicon の binary を提供。

macOS の binary は Apple の Developer ID 証明書で署名 (hardened runtime 有効、entitlement なし) し、Apple の notarize を通してある。`codesign -dvv "$(command -v hyoui)"` に `flags=0x10000(runtime)`、`Authority=Developer ID Application: ZunSystem Inc. (3QMEVK549R)`、`TeamIdentifier=3QMEVK549R` が出る。

### Cargo

```bash
cargo install --git https://github.com/kawaz/hyoui hyoui-cli
```

### ソースから

```bash
git clone https://github.com/kawaz/hyoui.git
cd hyoui
cargo build --release
# binary は target/release/hyoui
```

### Homebrew

```bash
brew install kawaz/tap/hyoui
```

> formula は release のたびに `release.yml` が
> [`kawaz/homebrew-tap`](https://github.com/kawaz/homebrew-tap) へ自動公開する。

対応 platform: Linux / macOS（Rust 1.89+、PTY と Unix socket を使うため Windows は未対応）。

## Quickstart

### 1 セッションを起動

```bash
# foreground (= 自動 attach)
hyoui run -- bash

# detached (= daemon だけ起動、stdout に session 名が出る)
SESS=$(hyoui run --detached --pty-stdin -- bash)
echo "started: $SESS"
```

### 別のターミナルから attach / list / kill

```bash
# session 一覧 (session 名 と socket path)
hyoui list

# 既存 session に attach (= 入出力を中継、Ctrl+Z 単発で suspend / fg で復帰)
hyoui attach "$SESS"

# read-only で覗き見
hyoui attach "$SESS" --mode=ro

# 終了 (子に SIGTERM)
hyoui kill "$SESS"
```

attach は daemon の screen state から 1 frame で画面を再描画する
([DR-0013](./docs/decisions/DR-0013-screen-emulator-and-attach-stability.md) §4 Phase A) ので、claude TUI のような alt screen 常駐アプリも
detach 直前の状態が綺麗に復元される。

### 自動操作: input / wait / screen / lock

```bash
# direct text と key の組み合わせ
hyoui input "$SESS" "text:ls -la" "key:Enter"

# 現在 visible state に対する match 待ち (= 過去 redraw の誤マッチが起きない)
hyoui input "$SESS" "wait:^Continue\\?" "key:Enter"

# binary 制御文字 (= ESC[A = Up arrow)
hyoui input "$SESS" "hex:1b5b41"

# multi-line script を bracketed paste で
hyoui input "$SESS" "paste:$(cat script.py)"

# 単独 wait (= 現在の visible state に対する regex マッチ、timeout つき)
hyoui wait "$SESS" "^\\$" --timeout=10s

# 画面 dump (= ANSI bytes、terminal で cat 再生可)
hyoui screen dump "$SESS"
hyoui screen dump "$SESS" --layer=both --rect=0,0,80,5

# 構造化 snapshot (= daemon は CBOR encoded StateSnapshotResponse、`--format=json` で CLI 段が JSON 変換)
hyoui screen snapshot "$SESS" --include=Cursor                            # CBOR (default、機械処理)
hyoui screen snapshot "$SESS" --include=Cells,Cursor,Mode
hyoui screen snapshot "$SESS" --include=Cursor,Mode --format=json | jq .  # JSON (jq に直接 pipe 可)

# 排他取得 (= 他 client が強制 ro、自分は leader 強制昇格)
hyoui lock acquire "$SESS" --timeout=30s
hyoui lock release "$SESS"

# tty I/O timeline をファイルに録画 (= jsonl)
# default (--input-secrecy=record-all) は stdin を素通しで記録する。secret を
#   打つ可能性があるなら --input-secrecy=never-record-stdin で stdin を丸ごと落とす。
hyoui record start "$SESS" --output session.jsonl --both
hyoui record list "$SESS"
hyoui record stop "$SESS" --all

# raw bytes を grep / 保存したい時は tail
hyoui tail "$SESS" --last-bytes=4096
# strict variant: 要求した window が scrollback から evict 済なら fail
hyoui tail "$SESS" --since=10s --since-strict
```

### session id と面

session id は小文字・ハイフン付きの UUID (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`) で、`hyoui list` は既定で全 session を並べる ([DR-0041](./docs/decisions/DR-0041-session-id-uuid-and-tags.md))。id は `--session-id` で起動側が先に決められ、無ければ hyoui が振る。

```bash
SID=$(uuidgen | tr A-Z a-z)              # 起動側で id を決める (標準形だけ受け付ける)
hyoui run --detached --session-id="$SID" -- claude
hyoui attach "$SID"                      # stdout を読まずに後続の操作を組める
```

- 大文字やハイフン無し・先頭だけの短縮は受け付けない (= 正規化しない、id はコピペで渡す)
- 同じ id の socket が既にあれば、相手の daemon が生きていても死んでいても run はエラーで起動しない。daemon が死んで残った socket は、lock が残っていれば `list` が片付ける。stale と出たら daemon が居ないことを確かめてから手で消す
- socket は `<状態の root>/sessions/<id>.sock` に置く。状態の root (= 面) は `HYOUI_STATE_DIR` → `$XDG_STATE_HOME/hyoui` (絶対パスの時だけ) → `$HOME/.local/state/hyoui` の順に決まる。面を分けたい時は面の `.envrc` で `HYOUI_STATE_DIR` だけを設定する。別の面の session は見えない
- hyoui が子プロセスへ足す env は `HYOUI_SESSION_ID` だけ (面の `HYOUI_STATE_DIR` は `--login` でも引き継ぐ)
- `run --tag key=value` で session に tag を付け (繰り返し可)、`list --tag key=value` (完全一致) / `list --tag key` (key があれば) で絞り込む。繰り返しは AND
- `--namespace` / `--all-namespaces` は今も受け付けて捨てる (stderr に注意を 1 行)。この受け付けは後の版で削除する

### 主な subcommand

| コマンド | 用途 |
|---|---|
| `hyoui run [--detached] [--session-id=UUID] [--tag=KEY=VALUE]... [--size=COLSxROWS] -- cmd args...` | PTY 起動・daemon 化 |
| `hyoui attach <session> [--mode=rw\|ro\|rw-no-leader]` | 入出力中継 (= screen state から画面復元) |
| `hyoui list [--tag=KEY[=VALUE]]... [--format=plain\|jsonl]` | アクティブ session を列挙 (= 今の面の全 session、`--tag` で絞る) |
| `hyoui kill <session> [--signal=NUM_OR_NAME]` | 子に signal 送出（default SIGTERM、name / number 両対応。例 `--signal KILL` / `--signal 9`） |
| `hyoui status <session>` | session 状態表示 (= clients / leader / lock / scrollback) |
| `hyoui set <session> <key>=<value>` | runtime 設定の変更 (例: `on-child-suspend=notify\|auto-resume`) |
| `hyoui input <session> <spec>...` | 入力注入 (= `text:` / `hex:` / `file:` / `paste:` / `key:` / `wait:` / `wait-idle:` spec) |
| `hyoui wait <session> <pattern>` | 現在 visible state に対する regex match 待ち |
| `hyoui screen dump <session>` | 画面 ANSI dump (= terminal で cat 再生可) |
| `hyoui screen snapshot <session>` | 構造化 state snapshot (= JSON / CBOR) |
| `hyoui lock acquire\|release <session>` | 排他制御 (= 自動操作の atomic 性。`unlock` は `lock release` の alias、`tx` は未実装) |
| `hyoui detach [session]` | 全 attach client を引き剥がす (daemon / 子は継続) |
| `hyoui record start\|stop\|list <session>` | tty I/O timeline を永続録画 (= jsonl / raw)。**⚠ stdin redaction は未配線** |
| `hyoui tail <session>` | raw bytes stream (= log / grep / asciinema 前段) |
| `hyoui config path\|show` | 設定ファイルのパス / 実効設定 (TOML) を表示 |
| `hyoui web daemon\|service\|passkey\|session ...` | web gateway (HTTP API とブラウザの画面) の起動と管理 ([MANUAL](./docs/MANUAL-ja.md) 参照) |

> **self-session (DR-0020)**: `hyoui run -- cmd` 配下の子プロセスには `HYOUI_SESSION_ID`
> が常時注入される。session を取る subcommand (status / set / wait / detach 等) は
> session を省略すると自セッションに解決される (= 中から自分を観測・操作できる)。
> `attach` だけは自セッションへの attach をネスト防止のため拒否する。

詳細仕様は [`docs/DESIGN-ja.md`](./docs/DESIGN-ja.md) と
[`docs/decisions/INDEX.md`](./docs/decisions/INDEX.md) を参照。

### Ctrl+Z ガード

attach は「走り続けている子を覗く窓」なので、窓の操作で子は止まらない。
attach 中の **Ctrl+Z 単発**は、クライアント自身を suspend して外側の shell に戻す
（= 子は走り続け、接続も保たれる。`fg` で同じ窓に戻る）。子に Ctrl+Z を届けたいときは
**2 連打**する（= 2 発ごとに子へ 1 発、余った 1 発が client suspend を起こす）。
接続そのものを畳むなら `hyoui detach <session>`。挙動は
`~/.config/hyoui/config.toml` の `[attach]` セクション
（`ctrlz_guard` / `ctrlz_guard_delay`、既定 1s）で変更できる。

## 既存ツールとの違い

hyoui は **terminal multiplexer ではない**。「人が中で生活する系」と「外側から
制御する系」で 2 段に整理する。

### 人が中で生活する系（hyoui の競合ではない、組み合わせて使える）

| | hyoui | tmux / screen | zellij |
|---|---|---|---|
| in-band prefix キー | **無し**（透過） | 必須（C-b / C-a） | 必須（C-p / C-q 等） |
| window / pane | 無し（1 session = 1 PTY） | 中心機能 | 中心機能 |
| 主用途 | 外部から駆動 | 人間が中で生活 | 人間が中で生活 |

→ 「tmux の中で hyoui を動かす」「zellij の pane で hyoui run する」が想定。

### 外側から制御する系（ここが hyoui の領域）

| | hyoui | abduco / dtach | shpool | Pexpect / Expect | ttyd / gotty | asciinema |
|---|---|---|---|---|---|---|
| 1 daemon 1 session モデル | ◯ | ◯ | ◯ | × | × | × |
| daemon が screen state 正本 | **◯** (vt100 base) | × | × | × | × | × |
| 外側 CLI からの入力注入 | **first-class** (`input` family) | × | × | library から call | ブラウザ経由 | 録画のみ |
| 現在 visible state に対する待ち合わせ | **first-class** (`wait` state-based) | × | × | `expect()` (= 子 PTY stream regex) | × | × |
| 構造化 snapshot / dump | **first-class** (`screen dump` / `screen snapshot`) | × | × | × | × | × |
| 録画 / replay | **record 出荷済**（`record start/stop/list`、jsonl/raw timeline）/ replay 追加予定 | × | × | × | × | 中心機能 |
| HTTP / ブラウザ gateway | **出荷済** (`hyoui web`: HTTP API、ブラウザの画面、passkey でのサインイン) | × | × | × | 中心機能 | replay のみ |
| daemon ライフサイクル | 起動と同時、子 exit で終了 | session manager 型 | 永続 server | 子と心中 | server 型 | N/A |

要するに「**1 daemon 1 session の透過 PTY ラッパー** に対して、**daemon 側で
screen state を正本管理**し、**外側から自動操作するための CLI / HTTP API** を
first-class で乗せる」のが hyoui の独自ポジション。
abduco / dtach は外側操作 API が無く、shpool は server 永続型、ttyd はブラウザ前提、
expect は library。「`expect` の使いやすさ」「`abduco` の attach 体験」「`ttyd` の遠隔操作」
の 3 つを CLI 一本で揃えるのが目標。

詳しい思想は [DR-0005](./docs/decisions/DR-0005-design-philosophy-external-automation.md)、
screen state 正本化と attach 復元の仕組みは
[DR-0013](./docs/decisions/DR-0013-screen-emulator-and-attach-stability.md) を参照。

## 名前について

「憑依」— 何かが宿って一体化し、宿主は一見ふつうに見えるが内側から動かしうる。
子プロセスに付き添い、一蓮托生で生き死にし、外側からは操縦ハンドルにもなる、
というこのツールの性格を表す（[DR-0002](./docs/decisions/DR-0002-project-naming.md)）。

## Status

当初の目的「claude を TUI から解放する」は、TTY 分離 / detach・attach の安定化 / web UI / embed モードまで到達して達成済み。現在の主用途は [ccmsg](https://github.com/kawaz/claude-ccmsg) (Claude Code セッション間メッセージング) のセッション実行基盤で、ccmsg の launcher が `hyoui run --detached -- claude …` でセッションを起動し、`hyoui input` がメッセージの配送経路、embed モードが ccmsg の webui に載る。単品 CLI としての改善は優先度低。

v0.x = **外側 API 確立期**。

- `run` / `attach` / `list` / `kill` + multi-attach + protocol cap negotiation:
  v0.1.0 で安定動作
- screen emulator 採用 + attach handshake redraw + state-based wait /
  snapshot / dump: [DR-0013](./docs/decisions/DR-0013-screen-emulator-and-attach-stability.md) Phase A/B で完了 (= **claude TUI 観戦 / 自動操作
  の核となる機能が動作する状態**)
- input family (= `text:` / `hex:` / `file:` / `paste:` / `key:` / `wait:` /
  `wait-idle:` spec) と `lock` / `unlock` の本実装も完了済（`tx` は未実装）
- `hyoui record start/stop/list` (= tty I/O timeline、jsonl/raw) は v0.2.2 で出荷。
  `--input-secrecy` は `record-all` (default) / `never-record-stdin` が有効。
  **`redact-after-prompt` は未実装で指定するとエラーになる** (Phase 5 予定)

**production readiness**:

- 動作確認済 platform: Linux x86_64 / aarch64, macOS Intel / Apple Silicon
- breaking change policy: **v0.x の間は minor bump で breaking 可**
  （API が固まるまで snake oil を売らない方針）
- production 利用: kawaz 自身が `claude` 駆動の daily-driver として使用
  (= eat your own dogfood)。業務運用にはまだ self-test 推奨
- **production stable の目安**: remaining 機能 (= record redaction 配線、replay、observability、L2 wait 等) の確立後

## ドキュメント

- [`docs/DESIGN-ja.md`](./docs/DESIGN-ja.md) — 現実装の説明（ドメイン + アーキテクチャ）
- [`docs/MANUAL-ja.md`](./docs/MANUAL-ja.md) — エンドユーザ向けレシピ集
- [`docs/decisions/INDEX.md`](./docs/decisions/INDEX.md) — 設計判断記録 (DR)
- [`docs/findings/`](./docs/findings/) — PoC 知見

## 質問 / Issue

- バグ・想定外挙動の報告:
  [bug report テンプレート](./.github/ISSUE_TEMPLATE/bug_report.md) を使って issue 起票。
- 機能要望:
  [feature request テンプレート](./.github/ISSUE_TEMPLATE/feature_request.md) を使って issue 起票。
- 純粋な質問・相談:
  まず [Discussion](https://github.com/kawaz/hyoui/discussions) で。

## License

MIT License — Yoshiaki Kawazu (@kawaz)

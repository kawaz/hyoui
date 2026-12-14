# hyoui justfile
#
# lint / test / build の正本。CI も手元も `just ci` を入口にして、検査の範囲を一致させる。
#
# 宣言順は意図的 = 利用頻度の高い recipe を上に並べ、`just --list` / `default` で目立たせる。

set shell := ["bash", "-euo", "pipefail", "-c"]

set script-interpreter := ["bash", "-euo", "pipefail"]

set positional-arguments

# 開発の作業場にだけ置く recipe (版上げ・push・公開の手順)。ファイルが無ければ読み飛ばす。
import? 'dev.just'

# default behaviour: alias for `list`
default: list

# show the recipe list
list:
    @just --list --unsorted

# ---------- atomic (lint / test / build) ----------

# cargo fmt --check + cargo clippy
[private]
lint-rust:
    cargo fmt --check
    cargo clippy --workspace --all-targets -- -D warnings

# unsafe 封じ込め gate: unsafe は sys/raw.rs / sys/signal.rs / sys/env.rs / sys/procstate.rs のみに限定。
# 他に漏れたら fail。grep がマッチ無しでも exit 0 扱いとする (= 漏れなし = 成功)。
[private]
[script]
lint-unsafe:
    leaked=$(grep -rnE '\bunsafe[[:space:]]+(fn|impl|trait|extern|\{)' crates/hyoui/src --include='*.rs' \
      | grep -v 'src/sys/raw.rs\|src/sys/signal.rs\|src/sys/env.rs\|src/sys/procstate.rs' || true)
    if [ -n "$leaked" ]; then
      echo "ERROR: unsafe leaked outside whitelisted files (sys/raw.rs, sys/signal.rs, sys/env.rs, sys/procstate.rs):" >&2
      echo "$leaked" >&2
      exit 1
    fi

# lint-rust + lint-unsafe
lint: lint-rust lint-unsafe

# assets の JS を node の test runner で回す (DR-0036 決定 5)。
#
# 対象は `crates/hyoui-web/tests/js/`。ここが見るのは複数タブの協調 core
# (`assets/auth-share.js`) の 7 性質で、実ブラウザでの通しは playwright が見る
# (= 役割が違う。fake では時間関係を組めるが実物の WebAuthn は動かない)。
#
# test は `assets/` の外に置く: `assets/` は include_dir で binary に埋め込まれるので、
# test file を中に置くと配布物に入る。
[script]
test-js:
    # **ディレクトリではなくファイルを渡す。** `node --test <dir>` を受け付ける
    # かは node の版で違い、古い版は位置引数を script path と解釈して
    # `Cannot find module` で落ちる (CI の runner 既定 node で実際に落ちた)。
    # ファイル glob なら `node --test` を持つ全ての版で通る。
    node --test crates/hyoui-web/tests/js/*.test.js

# cargo nextest (無ければ cargo test) で workspace のテスト (ARGS は runner にそのまま渡る。nextest なら `just test --no-capture`、cargo test なら `just test -- --nocapture`)。
# nextest を使う理由: テスト 1 本のハングを `.config/nextest.toml` の slow-timeout で
# 打ち切り、job 全体の timeout (cancelled) でなくそのテストの失敗として出すため。
# nextest 未導入のローカルは `cargo test` に落とす。CI (CI=true) で nextest が無いのは
# 打ち切りが無効になる事故なので fail させる。doctest は nextest 非対応なので別途実行。
#
# 終わった時 (成功でも失敗でも) に、test が sockat の置き場に残した物を消す
# (`crates/hyoui/examples/sockat-sweep.rs`)。片付けの失敗は test の結果に影響させない。
[script]
test *ARGS: lint test-js
    trap 'cargo run --quiet -p hyoui --example sockat-sweep || true' EXIT
    if cargo nextest --version >/dev/null 2>&1; then
        cargo nextest run --workspace --no-fail-fast "$@"
        cargo test --workspace --doc
    elif [ -n "${CI:-}" ]; then
        echo "error: cargo-nextest が CI に無い (ハング打ち切りが効かない)" >&2
        exit 1
    else
        cargo test --workspace --no-fail-fast "$@"
    fi

# cargo build --release --workspace
build: lint
    cargo build --release --workspace

# build then run the local binary, forwarding all args
[script]
run *ARGS: build
    ./target/release/hyoui "$@"

# lint + test + build (CI entry point)
ci: lint test build

# ---------- release notes ----------

# CHANGELOG.md から、指定した見出し (版番号、または Unreleased) の節の本文を出力する。節が無いか本文が空なら失敗する。
[script]
changelog version:
    body=$(awk -v heading="## [$1]" 'index($0, heading) == 1 { inside = 1; next } /^## \[/ { inside = 0 } inside' CHANGELOG.md)
    if [ -z "${body//[[:space:]]/}" ]; then
        echo "error: CHANGELOG.md に \"## [$1]\" の節が無いか、本文が空 (見出しと変更点を書く)" >&2
        exit 1
    fi
    printf '%s\n' "$body"

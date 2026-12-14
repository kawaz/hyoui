# PoC: xterm.js 5.3.0 の session ページ — 隠れている間の崩れ / 非 leader の content-fit / マウスとタッチ

結果と判断は `docs/findings/2026-11-12-web-xterm-visibility-fit-touch.md`。ここは道具の説明だけ。

stub gateway はリポの `crates/hyoui-web/assets/` を配る。実装前の修正候補は `variants.ts` の文字列パッチで、ページ URL の `poc_variant` で選んだものを配信時に当てる (variant のアンカーは実装前の `session.js` の文なので、実装後の `session.js` には当たらない)。実装後の計測は variant に `none` を渡して実 `session.js` をそのまま測る。

## ファイル

| ファイル | 役割 |
|---|---|
| `server.ts` | stub gateway (bun)。`assets/` をそのまま配り、`auth.js` だけ認証なしの stub に差し替える。`/api/sessions/<id>`・`/screen`・`/resize`・`/version` と WS `attach` (`hello` / `attach.info` / `resize.info` / `resize.result` / `leader.result`) を返す。`resize.info` と cap `resize-notify-v1` は DR-0044 の順序 (hello → attach.info → resize.info → binary、寸法が変わったら resize.result より前) で送り、`notify: false` で旧 daemon を模す。WS の向こうは `pty_helper.py` が起こした本物の PTY。`/screen` は PTY の生出力を、端末への問い合わせ sequence を落として返す (daemon の screen dump の代わり) |
| `pty_helper.py` | 子を PTY で起動し、stdin のフレーム (入力 bytes / resize) を中継する |
| `variants.ts` | `session.js` に当てるパッチ。ページ URL の `poc_variant=a,b,...` で選ぶ (server が Referer を見て当てる)。`expose` は観測用 (挙動を変えない) |
| `inkish.py` | claude code (Ink) 風の normal buffer TUI。SIGWINCH で「前回書いた行数だけ消して描き直す」 |
| `host.html` | ccmsg webui の端末枠を模した iframe の親。`hideIframe('display' / 'pane-display' / 'zero')`・`showIframe()`・`setPane(w, h)`、`?initial=display|zero` で隠れた状態のまま読み込む |
| `fit.html` / `fit.js` | T2 の単体ページ。与えた cols x rows の grid を W x H に置く方式 (`font` / `font-int` / `zoom` / `scale` / `scale-fixed`) を切り替えて検査する |
| `lib.mjs` | 計測スクリプトの共通部 |
| `t1.mjs` | T1 本体: アプリ 5 種 x 隠し方 6 種 x 戻すサイズ 2 種 x エンジン 2 種 |
| `t1b.mjs` | T1 補: top-level ページでの freeze (CDP `Page.setWebLifecycleState`) / DPR 変化 / bfcache |
| `t1c.mjs` | T1 補: 利用者が上へ scroll して読んでいる時に resize / 隠して戻しても位置が保たれるか |
| `t1d.mjs` | T1 補: `document.visibilityState` を差し替えた擬似 hidden で、resize の保留と再開の論理を確かめる |
| `t2.mjs` / `t2-sweep.mjs` | T2 の方式比較 / fontSize ごとの字送りのずれ |
| `t3.mjs` / `t3b.mjs` | T3 のタッチ観測 (縦横スワイプ・tap・長押し × マウス追跡 × buffer) / DECCKM・追従・出力中の操作 |
| `t4.mjs` | マウス: ドラッグ選択とコピー・wheel・リンクの click・mouse report の有無、縮小時の描画 (等倍・縮小 × マウス追跡 × normal / alt) |
| `t5.mjs` | 非 leader: 端末側の leader の寸法変更への追従、縮小 / 等倍・中央、行溢れ (vim と claude 風、幅 390 / 770 / 1280) |
| `t6.mjs` | 自動再取得が無いこと、表示に戻った時の WS 即時再接続、bfcache (合成 event)、旧 daemon の見え方 |
| `t7.mjs` | マウス追跡中のキー入力、tap でのリンク (等倍・縮小) |

## 動かし方

```sh
# 一時ディレクトリ (lines.txt を置き、子の cwd にする)
W=$(mktemp -d)
python3 -c "
for i in range(1,301): print(f'{i:4d} ─┼─ ▀▄█ あいう 日本語 line {i} ' + 'x'*((i*7)%60))" > "$W/lines.txt"
POC_CWD=$W bun server.ts 47812 &

export PLAYWRIGHT_CORE=<playwright-core の index.mjs の絶対パス> POC_BASE=http://127.0.0.1:47812 OUT_DIR=$W/out
mkdir -p "$OUT_DIR"
node t1.mjs none chromium,webkit all all     # 実 session.js
node t2.mjs chromium,webkit font,font-int,zoom,scale,scale-fixed
node t3.mjs none chromium embed
node t4.mjs chromium,webkit impl-leader,impl-scaled,impl-tiny
node t5.mjs chromium,webkit
node t6.mjs chromium
```

ブラウザは Playwright の headless Chromium / WebKit。手元で常駐している gateway・service と `~/.config/hyoui` には触れない。

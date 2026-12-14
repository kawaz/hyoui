# web session ページ (xterm.js 5.3.0): 隠れている間の崩れ / 非 leader の content-fit / マウスとタッチ

- 日付: 2026-11-12
- 対象: `crates/hyoui-web/assets/session.js` / `session.html` / `style.css` (session ページ) と vendor の xterm.js 5.3.0 (DOM renderer、addon unicode11 / web-links)
- 設計の正本: DR-0039 決定 6 (サイズ違い) / 決定 7 (マウス)、DR-0044 (`resize.info`)
- PoC と計測スクリプト: `docs/research/poc/2026-11-12-xterm-visibility-fit-touch/` (stub gateway + 本物の PTY。実装前の修正候補は `variants.ts` の文字列パッチ、実装後は variant なしで実 `session.js` を測る)
- 環境: macOS、Playwright (playwright-core 1.64.0-alpha) の headless Chromium 155.0.8059.12 / headless WebKit 26.6。タッチは Chromium = `devices['Pixel 7']` + CDP `Input.dispatchTouchEvent`、WebKit = `devices['iPhone 15']` + Playwright の `tap` (WebKit のスワイプは JS で投げた合成 event = ハンドラの論理だけの確認)
- アプリの category: TUI alt screen = vim / line-oriented = less・bash (`cat`) / REPL = python。加えて claude code を模した normal buffer の TUI (`inkish.py`)

## T1: 隠れている間にサイズが変わり、戻ると崩れる

### 観測した事実 (実装前)

`t1.mjs` (ccmsg と同じく iframe に埋め、隠す → 枠を 1200x800 / 560x360 に変える → 戻す。各 10 ケース = アプリ 5 x サイズ 2):

| エンジン | 隠し方 | PTY へ 2x2 を送った | 戻した後の grid が枠の提案より狭い | 戻した後に最下端に居ない |
|---|---|---|---|---|
| Chromium | iframe `display:none` / 親 `display:none` | 0 / 10 | 0 | 0 |
| Chromium | 枠を 0x0 | **10 / 10** | 1 (167 vs 171 桁) | 0 |
| Chromium | 隠れたまま読み込み (`display:none`) | 0 / 10 | 0 | 0 |
| Chromium | 0x0 のまま読み込み | **10 / 10** | 0 | 0 |
| Chromium | 隠さずに枠を変える (対照) | 0 / 10 | 0 | 0 |
| WebKit | iframe `display:none` / 親 `display:none` | 0 / 10 | 0 | **4** (rows が増えた 1200x800 の 4 アプリ) |
| WebKit | 枠を 0x0 | **10 / 10** | **10** (167 vs 171、76 vs 77) | **8** |
| WebKit | 隠れたまま読み込み (`display:none`) | **10 / 10** | **10** | 0 |
| WebKit | 0x0 のまま読み込み | **10 / 10** | **10** | 0 |
| WebKit | 隠さずに枠を変える (対照) | 0 / 10 | 0 | **4** |

- 全ケースで DOM の行と buffer の行は一致した (描画が止まったままのケースは 0)
- `document.visibilityState` は iframe を `display:none` にしても `visible` のまま。iframe の中では `visibilitychange` は発火しない
- 2x2 に一度落ちた normal buffer は、2 桁への reflow で scrollback から溢れた履歴が消え、戻すと行の途中から始まる断片が先頭に残る (WebKit / bash: 先頭行 `e 242 xxxxxxxxxx`)
- 「最下端に居ない」は rows が増える resize で起きる (WebKit は毎回、Chromium は時々)。プロンプトや入力欄が画面外に出る
- freeze (CDP `Page.setWebLifecycleState`) 中の resize、DPR 1→2 の変化は崩れなかった。bfcache は両エンジンとも戻ると `pageshow persisted=false` (通常の再読み込み) で、復帰経路を通せなかった

### 原因

1. **0 サイズの枠から寸法を出して PTY に送る**
   - なぜ 2x2 か: resize の提案は枠が描画されているかを見ずに FitAddon の `proposeDimensions()` を呼び、addon は内容幅 0 でも最小値 `cols=2, rows=1` を返していた。WebKit は `display:none` の iframe の中で読み込んでも `#term` が border+padding だけの 10x10 にレイアウトされ、同じ値を返す
   - なぜ崩れるか: PTY が 2x2 になると子が 2 桁で描き直し、ブラウザ側も normal buffer を 2 桁に reflow する。1 行が数十行に割れて scrollback の上限を超え、古い履歴が捨てられる
2. **1 回の提案で決めきれない** (枠より 4 桁狭い grid で止まる)
   - なぜ狭いか: セル幅 (`_renderService.dimensions.css.cell.width`) は DOM renderer が `round(cols × 文字幅) / cols` で出すので今の cols に依存し (2 桁の時 7.00、167 桁の時 6.844)、2x2 から測ると 1 桁あたりを大きく見積もる
   - なぜ直らないか: grid を変えた後の再計算は 171 桁を返すが、枠の寸法は変わらないので誰も測り直さない
3. **viewport が上へずれる** (= 最下端に居ない)
   - xterm 5.3 は rows が増える resize の中で `ydisp` を動かし、その中で `onScroll` も発火する
   - 枠の寸法が変わるとブラウザが viewport 要素の `scrollTop` を clamp して scroll event を出し、xterm はそれを読んで `ydisp` を動かす。この scroll event は ResizeObserver より先に来る。0 サイズの枠では `scrollTop` が 0 に clamp され、scrollback の先頭まで飛ぶ
4. 描画の停止とセル寸法の測り損ねは観測されなかった: xterm 5.3 の RenderService は IntersectionObserver で隠れている間の描画を保留し、見えた時に全行を描き直す。セル寸法が 0 のまま開いた時も見えた時に測り直す

「真っ黒のまま」は headless では再現できなかった。

### 採用した方式 (実装済み)

| 処理 | 中身 | どの原因に効くか |
|---|---|---|
| 可視判定 | `#term` の内容 box (client 寸法 - padding) が 0 か `document.visibilityState === 'hidden'` なら寸法を出さない | 1 |
| 再提案 | grid を変えた直後に 1 回だけ測り直す | 2 |
| スクロール位置の保持 | 「最下端からの距離」を、利用者の scroll (viewport 要素の scroll event) と出力 (`onScroll`) だけで記録する。grid を変える呼び出しの中と、viewport 要素の高さが変わった時の scroll event は記録に入れず、grid を変えた後・枠の寸法が変わった後・表示に戻った後の 2 フレーム後にその距離へ戻す | 3 (最下端に居た人は最下端へ、上を読んでいた人はその位置へ) |
| 表示に戻った時 | `visibilitychange` → visible、`pageshow` (persisted)、`#term` の 0 → 非 0 で、寸法の合わせ直し → `term.refresh(0, rows-1)` → スクロール位置の復元を 1 回行い、WS が切れていれば backoff を待たずに繋ぎ直す | 実機でしか起きない描画停止と、iOS が背面で WS を切った後の古い画面への保険 |
| bfcache | WS を閉じるのを `beforeunload` から `pagehide` に移し、`pageshow` の persisted で閉じた印を外して繋ぎ直す | `beforeunload` が閉じた印を立てたままにするので、bfcache から戻ると WS が二度と繋がらない |

xterm.js 5.3 の `onScroll` は利用者の scroll (viewport 要素の scroll event 経由) では発火しないので (`suppressScrollEvent`)、記録には viewport 要素の `scroll` event も使う。`term.onScroll` だけで記録する形と、利用者の操作 (wheel / key) の直後に記録する形は、PoC で「上を読んでいる」状態を取り損ねて最下端へ引き戻した (WebKit の wheel は scroll が非同期に効く)。

### 実装後の計測

`t1.mjs` (実 `session.js`、同じ 120 ケース = エンジン 2 x アプリ 5 x 隠し方 6 x サイズ 2): **OK 120 / 120**、PTY への 2x2 送信 0 件。判定は「grid = PTY = 枠の提案」「DOM = buffer」「最下端に居る」の全部。

- `t1b.mjs` (top-level ページで freeze / DPR 1→2 / 戻る): 12 ケースとも grid = 提案 = PTY、最下端
- `t1c.mjs` (wheel で 40 行上を読んでいる時に、隠す → 枠を 1200x800 に → 戻す): 6 ケース (2 エンジン x 隠さない / `display:none` / 0x0) とも 40 行上を保った (`vy=211/base=251`)。実装前は Chromium の 0x0 で最下端へ、WebKit の 0x0 で先頭へ飛んでいた
- `t1d.mjs` (`visibilityState` を差し替えた擬似 hidden の間に viewport を 900x600 → 1300x900): hidden の間は resize を送らず、visible で 1 回 (184x58) 送って最下端 (両エンジン)
- `t6.mjs`: 30 秒置いても `screen` の取得は接続時の 1 回のまま (両エンジン)。upgrade を断って backoff を 8 秒まで伸ばした後、visible に戻すと 3ms (Chromium) / 55ms (WebKit) で繋ぎ直した。合成の `pagehide` (persisted) で WS を閉じ、`pageshow` (persisted) で繋ぎ直した

## T2: 非 leader の表示 (中身優先、崩さず縮小、余れば中央)

### 採用した方式 (実装済み、DR-0039 決定 6)

- grid は PTY の寸法 (`resize.info`) に一致させ、`term.resize` は `resize.info` を受けた時だけ呼ぶ (cap `resize-notify-v1` の無い旧 daemon の leader は `resize.result` の成功で変える)
- 表示の規則は leader / 非 leader で同じ: 今の grid (既定 fontSize での実寸) を `#term` の内容 box に収める。収まれば等倍で中央、収まらなければ縦横比を保って `transform: scale()` で縮めて中央。余白は斜線にして端末の背景と見分ける
- leader は常に枠に合わせて PTY を resize する (`?resize=` と「auto-resize」の切り替えは無い)。非 leader は resize を送らない
- 縮小中のマウス座標は T3 のマウスの層が直す (xterm は「マウス位置 − 画面要素の見た目の左端」を縮小前のセル幅で割るので、見た目の左上を原点に 1/scale 倍して渡し直す)
- 旧 daemon の非 leader は PTY の寸法が分からないので、理由と対処 (`hyoui upgrade <session>`) を枠の上に出す

### 方式を選んだ根拠 (実装前の比較)

`t2.mjs` / `t2-sweep.mjs` (単体ページ `fit.html`)。ずれ = 各セルの glyph の左端が見た目のセル格子から何セル離れているかの最大値。

| エンジン | grid → 枠 | 方式 | ずれ (セル) | マウス (四隅 + 中央) | ドラッグ選択 |
|---|---|---|---|---|---|
| Chromium | 120x40 → 600x400 | fontSize 8.66 (小数) | 0.114 | 5/5 | ○ |
| Chromium | 〃 | fontSize 8 (整数) | 0.003 | 5/5 | ○ |
| Chromium | 〃 | CSS `zoom` | 0.329 | **1/5** | × |
| Chromium | 〃 | `transform: scale()` (補正なし) | 0.205 | **1/5** | × |
| Chromium | 〃 | `transform: scale()` + 座標補正 | 0.205 | 5/5 | ○ |
| WebKit | 120x40 → 600x400 | fontSize 8.66 (小数) | **0.896** | 5/5 | ○ |
| WebKit | 〃 | fontSize 8 (整数) | 0.237 | 5/5 | ○ |
| WebKit | 〃 | `transform: scale()` + 座標補正 | 0.462 | 5/5 | ○ |
| Chromium | 200x60 → 390x600 | fontSize 3 (整数) | **1.469** | 5/5 | ○ |
| WebKit | 〃 | fontSize 3 (整数) | **2.031** | 5/5 | ○ |
| 両方 | 〃 | `transform: scale()` + 座標補正 | 0.34 / 0.70 (= 13px 等倍と同じ並び) | 4/5 | ○ |

- fontSize ごとの字送りのずれ (160x40、縮小なし): WebKit は 8:0.23 / 13:0.575 / 7 以下で 1.44〜1.77、Chromium は 8:0 / 13:0.272 / 5 以下で 0.7〜1.2。fontSize を縮める方式は大きさごとにずれが変わり、7px 以下で罫線が 1〜2 桁寄る
- `transform: scale()` は既定サイズの描画そのものを縮めるので、どの縮小率でも glyph の並びが等倍と同じになる (実装後の計測で、縮小を外した時との位置の差が 0)。CSS `zoom` も `getBoundingClientRect` が縮小後の値を返すので、`transform` と同じく座標補正が要る

### 実装後の計測

`t4.mjs` (sink の PTY に DECSET とテキストを流す。impl-scaled = 非 leader の 160x50 を 900x600、impl-tiny = 非 leader の 200x60 を 390x600、impl-leader = 等倍):

| 項目 | 結果 (両エンジン、48 ケース) |
|---|---|
| 縮小 | impl-scaled 0.7693 倍・impl-tiny 0.2681 倍、枠の内側、余白は左右・上下で等分 |
| 描画 | 縮小を外した時と glyph の位置の差 0.000 セル (横・縦)、行の溢れ 0 |
| ドラッグ選択とコピー | 全ケースで期待の文字列 (等倍・縮小、マウス追跡 none / 1000 / 1002 / 1003 × normal / alt) |
| wheel | normal は scrollback が動く、alt は矢印キー列、mouse report 0 |
| リンクの click | OSC 8・素の URL とも開く、mouse report 0 (WebKit の `open2` は 1 回の click で `window.open` 1 回 + 空タブが残るもの。下の「未検証」) |

`t5.mjs` (非 leader、端末側の leader が 120x40 → 80x24 → 200x60 → 60x20 と変える。幅 390 / 770 / 1280、vim と claude 風):

- 全 48 ケースで grid = PTY の寸法、枠の内側、中央 (左右・上下の余白の差 1px 以内)
- 枠より大きい grid は縮小 (390 幅の 200x60 は 0.265 倍)、小さい grid は等倍 (1280 幅の 80x24 は scale 1)
- 行溢れなし: vim は表示中の行番号が 1 ずつ増え、ステータス行が最終行にある。claude 風は最後の枠の上辺が `╭…╮` で cols 桁ちょうど

`t6.mjs` (旧 daemon 相当 = cap なし): leader は従来どおり枠に合わせて resize し grid が追従 (123x32)。非 leader は grid が 80x24 のまま、PTY は 120x40 で、枠の上に案内 (「この session の daemon は PTY の寸法を知らせない版のため、leader でないこの画面は寸法が実際と違うと崩れます。端末で `hyoui upgrade <session>` を実行して daemon を更新してください。」) が出た。

スクリーンショット: `t5-<engine>-w<390|770|1280>-<vim|inkish>-120x40.png`、`t6-<engine>-old-daemon-leader-<true|false>.png` (計測時の一時ディレクトリに出力し、リポには置いていない)。

## T3: マウスとタッチ

### 観測した事実 (実装前)

`t3.mjs` (Chromium、Pixel 7、PTY は入力を捨てる `cat`。縦スワイプは 200px = 13.2 セル、長押しは 900ms):

| マウス追跡 | buffer | 上スワイプ | 下スワイプ | tap | 長押し |
|---|---|---|---|---|---|
| なし | normal (scrollback あり) | 0B | 0B **vy-1** | 0B focus | 0B focus |
| なし | alt | **0B (何も起きない)** | **0B** | 0B focus | 0B focus |
| 1000 / 1002 (+1006) | normal / alt | 0B、動かない | 0B、動かない | 22B mouse×2 | **22B mouse×2** |
| 1003 (+1006) | normal / alt | 0B、動かない | 0B、動かない | 34B mouse×3 | **34B mouse×3** |

マウス (`t4.mjs` の対照 = 実装前の `session.js`): 追跡中はドラッグ選択が空、ドラッグで mouse report 2〜9 個、wheel で report 1〜2 個 (scrollback は動かない)。

### 原因

1. **スワイプでほとんどスクロールしない**: 指を置いた要素は行の中の `<span>` で、xterm 5.3 の DOM renderer は描画のたびに行の中の span を作り直す。1 行 scroll した時点で指の下の span が DOM から外れ (`isConnected=false`)、以降の `touchmove` / `touchend` は外れた node に送られて `#term` にも `.xterm` にも届かない (上 10 回 → 下 10 回のスワイプで、`#term` に届いた touchmove は 11 回)。加えて xterm 5.3 の touch 処理はマウス追跡が無い時の normal buffer しか扱わない
2. **tap と長押しが mouse report になる**: 互換 mouse event (mousedown / mouseup) を xterm がそのまま report にする

### 採用した方式 (実装済み、DR-0039 決定 7)

- TUI へのマウス転送は常に止める。アプリの DECSET には触れない。1 つの capture phase の層が、追跡中の左 press を修飾キー付きで渡し直して xterm 自身の選択にし (Mac は Option + `macOptionClickForcesSelection`、他は Shift)、押している間の move と mouseup を document へ直接渡して report を作る `.xterm` を通さず、ボタンなしの move と mouseup をリンク検出の `.xterm-screen` へ bubble させずに渡し、左以外のボタンを捨て、縮小中は座標を直し、追跡中の wheel を scrollback / 矢印キー列にする
- `.xterm-rows { pointer-events: none }` で touch の target を作り直されない `.xterm-screen` に固定する。xterm の report・選択・リンクは画面要素からの座標で決まるので影響しない (T2 の検査を当てた状態でも、マウス 5/5・ドラッグ選択・リンク hover・click focus・IME textarea が変わらなかった)
- `#term` に `touch-action: pan-x pinch-zoom` と `overscroll-behavior: contain`。縦スワイプは capture phase で扱い、指の移動量 1 セル高 (縮小時は見た目のセル高) = 1 行、端数は持ち越す。normal buffer は `scrollLines`、alt screen は矢印キー列 (DECCKM に従う)。スワイプと 500ms 超の長押しは `touchend` の `preventDefault` で互換 mouse event を出させない
- tap は既存の focus の切り替えとリンクを開くことだけになる (互換 mouse event は上の層で report にならない)
- 慣性は持たない (alt screen で指を離した後も矢印キーを送り続けることになるため)

判断が要る点: alt screen でマウス追跡しているアプリ (vim の `mouse=a` 等) では、縦スワイプと wheel が矢印キーになるので、表示の scroll ではなくカーソル移動になる。

### 実装後の計測

`t3.mjs` (実 `session.js`、Chromium は CDP touch、WebKit は tap が本物でスワイプは合成):

| マウス追跡 | buffer | 上スワイプ | 下スワイプ | 横スワイプ | tap | 長押し |
|---|---|---|---|---|---|---|
| なし / 1000 / 1002 / 1003 | normal (scrollback あり) | 0B | 0B **vy-13** | 0B | **0B** focus | **0B** |
| 〃 | normal (scrollback なし) | 0B | 0B | 0B | **0B** focus | **0B** |
| 〃 | alt | **39B ↓×13** | **39B ↑×13** | 0B | **0B** focus | **0B** |

両エンジンとも同じ。ページは全ケースで動かなかった (`scrollY` 0)。

- `t3b.mjs` (Chromium): DECCKM 中の alt は `ESC O A/B` ×13。5px 刻み 30 回 (9.84 セル) で 9 行 / 矢印 9 個。下 200px → 上 100px で -7 行。出力が流れている最中の下スワイプは vy-12、tap は report 0 + focus
- `t7.mjs` (両エンジン、等倍と 200x60 の縮小 0.27〜0.28 倍、マウス追跡 none / 1003): tap で素の URL と OSC 8 のリンクが開き、文字の上の tap は何も開かず、mouse report は全部 0。focus 中のキー入力 `xy` + Enter は `"xy\r"` として PTY に届いた (追跡中も遮断されない)
- `t4.mjs`: 上の T2 の表 (選択・コピー・wheel・リンク、全ケース mouse report 0)

## 実物の gateway と daemon での確認

一時ディレクトリに `HYOUI_STATE_DIR` / `XDG_CONFIG_HOME` / `XDG_STATE_HOME` / `XDG_RUNTIME_DIR` を向け、`hyoui web daemon add` → `web daemon run` で gateway を 127.0.0.1:47950 に起こし (assets はリポの `assets/`)、`hyoui run --detached --pty-stdin -- bash` で session を作り、`hyoui web passkey add --endpoint http://localhost:47950/` の招待 URL を headless Chromium の仮想 authenticator (CDP `WebAuthn.addVirtualAuthenticator`) で登録した。端末側の leader は `hyoui attach <session>` を PTY (100x30) で起こし、その PTY の寸法を変えた。

```text
browser joined {"grid":"100x30","label":"100x30","leader":false,"notify":true,"mode":"rw"}
cli pty 140x45 -> browser {"grid":"140x45","label":"140x45 · 85%","leader":false,"notify":true,"mode":"rw"}
cli pty 70x20 -> browser {"grid":"70x20","label":"70x20","leader":false,"notify":true,"mode":"rw"}
cli pty 200x60 -> browser {"grid":"200x60","label":"200x60 · 63%","leader":false,"notify":true,"mode":"rw"}
cli pty 100x30 -> browser {"grid":"100x30","label":"100x30","leader":false,"notify":true,"mode":"rw"}
```

非 leader のブラウザは `resize.info` で端末側の寸法に追従し、枠より大きい時は縮小した。

## 未検証

- 本物の背面タブ (Chrome / Safari のタブ切り替え、iPad Safari のアプリ切り替え、Chrome の Memory Saver) でのサイズ変化と描画。headless では `visibilityState` が常に `visible` で背面タブを作れない。表示に戻った時の処理と hidden 中の resize 保留は、`visibilityState` を差し替えた擬似 event で論理だけを確かめた
- 「真っ黒のまま」の再現 (headless では描画の停止 0)
- bfcache の本物の復帰 (両エンジンとも `persisted=false` で通せない)。`pagehide` / `pageshow` (persisted) の処理は合成 event で確かめた
- iOS 実機 (iPhone / iPad Safari、PWA): 縦スワイプの追従感、ページが動かないこと、長押しの callout と選択との関係、tap でのリンク、iPadOS の `navigator.platform` (`MacIntel` なら Mac の Option 経路になる見込み)
- 非 Mac の実機での Shift 経路 (headless は macOS 上で実行したので Option 経路だけを通った)
- ダブル / トリプルクリックの単語・行選択
- WebKit headless でリンクを開くと、`window.open` は 1 回 (= 二重 activate ではない) だが、`openTerminalLink` が開いた名前付きの空タブに `rel=noopener noreferrer` の `<a target>` が載らず、別のタブで URL が開いて空タブ (`about:blank`) が残る (実装前の `session.js` でも同じ。Chromium は 1 タブ)。実 Safari での挙動は未確認で、今回は直していない

## 調査の前提と実物の食い違い

- 「ccmsg の webui は hyoui を `?embed=1` で iframe に埋め、自分のタブ切り替えで iframe を隠す」という前提: ccmsg-webui ([kawaz/ccmsg-webui](https://github.com/kawaz/ccmsg-webui) の `src/ui/Main.tsx`、2026-11-12 時点) はタブを切り替えると iframe を DOM から外し、戻ると作り直す (再読み込み)。埋め込み URL は `embed=1&resize=1` (`src/terminal-url.ts`)。`resize=` は今の session ページでは読まないので、付いていても害は無い
- 「隠れている間に `scheduleFit` が走り 0 サイズから 2x2 を送る」という仮説は、`display:none` では成り立たず、0 サイズの枠と「WebKit で隠れたまま読み込む」で成り立った

## 計測の実出力

<details>
<summary>実装後: t4 (選択・コピー・wheel・リンク・縮小の描画)</summary>

```text
chromium | impl-leader | 1000 | normal | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-leader | 1000 | alt | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-leader | 1002 | normal | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-leader | 1002 | alt | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-leader | 1003 | normal | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-leader | 1003 | alt | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-leader | none | normal | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-leader | none | alt | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-scaled | 1000 | normal | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-25 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-scaled | 1000 | alt | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow25/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-scaled | 1002 | normal | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-25 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-scaled | 1002 | alt | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow25/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-scaled | 1003 | normal | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-25 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-scaled | 1003 | alt | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow25/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-scaled | none | normal | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-scaled | none | alt | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-tiny | 1000 | normal | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-75 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-tiny | 1000 | alt | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow75/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-tiny | 1002 | normal | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-75 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-tiny | 1002 | alt | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow75/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-tiny | 1003 | normal | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-75 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-tiny | 1003 | alt | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow75/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-tiny | none | normal | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
chromium | impl-tiny | none | alt | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open1 mouse0/arrow0/other0 | plain:open1 mouse0/arrow0/other0
webkit | impl-leader | 1000 | normal | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-leader | 1000 | alt | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-leader | 1002 | normal | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-leader | 1002 | alt | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-leader | 1003 | normal | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-leader | 1003 | alt | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-leader | none | normal | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-leader | none | alt | - | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-scaled | 1000 | normal | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-25 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-scaled | 1000 | alt | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow25/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-scaled | 1002 | normal | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-25 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-scaled | 1002 | alt | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow25/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-scaled | 1003 | normal | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-25 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-scaled | 1003 | alt | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow25/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-scaled | none | normal | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-scaled | none | alt | scale=0.7693 visual=842.4x577.0 inside=true margins=11.6,23.2/0.1,0.1 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-tiny | 1000 | normal | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-75 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-tiny | 1000 | alt | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow75/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-tiny | 1002 | normal | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-75 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-tiny | 1002 | alt | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow75/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-tiny | 1003 | normal | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-75 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-tiny | 1003 | alt | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow75/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-tiny | none | normal | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy-20 mouse0/arrow0/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
webkit | impl-tiny | none | alt | scale=0.2652 visual=363.0x238.7 inside=true margins=0.1,4.1/169.3,169.3 aspectDiff=0 glyphShift=0.000x0.000 overflowRows=0 | sel=ok | copy=ok | drag:mouse0/arrow0/other0 | click+hover:mouse0/arrow0/other0 | wheel:vy0 mouse0/arrow20/other0 | osc8:open2 mouse0/arrow0/other0 | plain:open2 mouse0/arrow0/other0
```

</details>

<details>
<summary>実装後: t5 (非 leader の追従・縮小・中央・行溢れ)</summary>

```text
chromium | w=390 | vim | pty=120x40 | grid=120x40 | label="120x40 · 44%" | scale=0.439 | inside=true | centered=true | margins=0.1,0.1,256.9,256.9 | numbered=38 consecutive=true statusAtBottom=true
chromium | w=390 | vim | pty=80x24 | grid=80x24 | label="80x24 · 65%" | scale=0.652 | inside=true | centered=true | margins=0.1,0.1,271.3,271.3 | numbered=17 consecutive=true statusAtBottom=true
chromium | w=390 | vim | pty=200x60 | grid=200x60 | label="200x60 · 27%" | scale=0.265 | inside=true | centered=true | margins=0.1,0.1,269.3,269.3 | numbered=58 consecutive=true statusAtBottom=true
chromium | w=390 | vim | pty=60x20 | grid=60x20 | label="60x20 · 86%" | scale=0.862 | inside=true | centered=true | margins=0.1,0.1,259.4,259.4 | numbered=12 consecutive=true statusAtBottom=true
chromium | w=390 | inkish | pty=120x40 | grid=120x40 | label="120x40 · 44%" | scale=0.439 | inside=true | centered=true | margins=0.1,0.1,256.9,256.9 | boxTop=ok
chromium | w=390 | inkish | pty=80x24 | grid=80x24 | label="80x24 · 65%" | scale=0.652 | inside=true | centered=true | margins=0.1,0.1,271.3,271.3 | boxTop=ok
chromium | w=390 | inkish | pty=200x60 | grid=200x60 | label="200x60 · 27%" | scale=0.265 | inside=true | centered=true | margins=0.1,0.1,269.3,269.3 | boxTop=ok
chromium | w=390 | inkish | pty=60x20 | grid=60x20 | label="60x20 · 86%" | scale=0.862 | inside=true | centered=true | margins=0.1,0.1,259.4,259.4 | boxTop=ok
chromium | w=770 | vim | pty=120x40 | grid=120x40 | label="120x40 · 89%" | scale=0.894 | inside=true | centered=true | margins=0.1,0.1,120.5,120.5 | numbered=38 consecutive=true statusAtBottom=true
chromium | w=770 | vim | pty=80x24 | grid=80x24 | label="80x24" | scale=1.000 | inside=true | centered=true | margins=92.1,92.1,208.6,208.6 | numbered=17 consecutive=true statusAtBottom=true
chromium | w=770 | vim | pty=200x60 | grid=200x60 | label="200x60 · 54%" | scale=0.540 | inside=true | centered=true | margins=0.1,0.1,145.7,145.7 | numbered=58 consecutive=true statusAtBottom=true
chromium | w=770 | vim | pty=60x20 | grid=60x20 | label="60x20" | scale=1.000 | inside=true | centered=true | margins=160.6,160.6,238.6,238.6 | numbered=12 consecutive=true statusAtBottom=true
chromium | w=770 | inkish | pty=120x40 | grid=120x40 | label="120x40 · 89%" | scale=0.894 | inside=true | centered=true | margins=0.1,0.1,120.5,120.5 | boxTop=ok
chromium | w=770 | inkish | pty=80x24 | grid=80x24 | label="80x24" | scale=1.000 | inside=true | centered=true | margins=92.1,92.1,208.6,208.6 | boxTop=ok
chromium | w=770 | inkish | pty=200x60 | grid=200x60 | label="200x60 · 54%" | scale=0.540 | inside=true | centered=true | margins=0.1,0.1,145.7,145.7 | boxTop=ok
chromium | w=770 | inkish | pty=60x20 | grid=60x20 | label="60x20" | scale=1.000 | inside=true | centered=true | margins=160.6,160.6,238.6,238.6 | boxTop=ok
chromium | w=1280 | vim | pty=120x40 | grid=120x40 | label="120x40" | scale=1.000 | inside=true | centered=true | margins=210.6,210.6,88.6,88.6 | numbered=38 consecutive=true statusAtBottom=true
chromium | w=1280 | vim | pty=80x24 | grid=80x24 | label="80x24" | scale=1.000 | inside=true | centered=true | margins=347.1,347.1,208.6,208.6 | numbered=17 consecutive=true statusAtBottom=true
chromium | w=1280 | vim | pty=200x60 | grid=200x60 | label="200x60 · 86%" | scale=0.863 | inside=true | centered=true | margins=31.2,31.2,0.1,0.1 | numbered=58 consecutive=true statusAtBottom=true
chromium | w=1280 | vim | pty=60x20 | grid=60x20 | label="60x20" | scale=1.000 | inside=true | centered=true | margins=415.6,415.6,238.6,238.6 | numbered=12 consecutive=true statusAtBottom=true
chromium | w=1280 | inkish | pty=120x40 | grid=120x40 | label="120x40" | scale=1.000 | inside=true | centered=true | margins=210.6,210.6,88.6,88.6 | boxTop=ok
chromium | w=1280 | inkish | pty=80x24 | grid=80x24 | label="80x24" | scale=1.000 | inside=true | centered=true | margins=347.1,347.1,208.6,208.6 | boxTop=ok
chromium | w=1280 | inkish | pty=200x60 | grid=200x60 | label="200x60 · 86%" | scale=0.863 | inside=true | centered=true | margins=31.2,31.2,0.1,0.1 | boxTop=ok
chromium | w=1280 | inkish | pty=60x20 | grid=60x20 | label="60x20" | scale=1.000 | inside=true | centered=true | margins=415.6,415.6,238.6,238.6 | boxTop=ok
webkit | w=390 | vim | pty=120x40 | grid=120x40 | label="120x40 · 44%" | scale=0.439 | inside=true | centered=true | margins=0.1,0.1,256.9,256.9 | numbered=38 consecutive=true statusAtBottom=true
webkit | w=390 | vim | pty=80x24 | grid=80x24 | label="80x24 · 65%" | scale=0.652 | inside=true | centered=true | margins=0.1,0.1,271.3,271.3 | numbered=17 consecutive=true statusAtBottom=true
webkit | w=390 | vim | pty=200x60 | grid=200x60 | label="200x60 · 27%" | scale=0.265 | inside=true | centered=true | margins=0.1,0.1,269.3,269.3 | numbered=58 consecutive=true statusAtBottom=true
webkit | w=390 | vim | pty=60x20 | grid=60x20 | label="60x20 · 86%" | scale=0.862 | inside=true | centered=true | margins=0.1,0.1,259.4,259.4 | numbered=12 consecutive=true statusAtBottom=true
webkit | w=390 | inkish | pty=120x40 | grid=120x40 | label="120x40 · 44%" | scale=0.439 | inside=true | centered=true | margins=0.1,0.1,256.9,256.9 | boxTop=ok
webkit | w=390 | inkish | pty=80x24 | grid=80x24 | label="80x24 · 65%" | scale=0.652 | inside=true | centered=true | margins=0.1,0.1,271.3,271.3 | boxTop=ok
webkit | w=390 | inkish | pty=200x60 | grid=200x60 | label="200x60 · 27%" | scale=0.265 | inside=true | centered=true | margins=0.1,0.1,269.3,269.3 | boxTop=ok
webkit | w=390 | inkish | pty=60x20 | grid=60x20 | label="60x20 · 86%" | scale=0.862 | inside=true | centered=true | margins=0.1,0.1,259.4,259.4 | boxTop=ok
webkit | w=770 | vim | pty=120x40 | grid=120x40 | label="120x40 · 89%" | scale=0.894 | inside=true | centered=true | margins=0.1,0.1,120.5,120.5 | numbered=38 consecutive=true statusAtBottom=true
webkit | w=770 | vim | pty=80x24 | grid=80x24 | label="80x24" | scale=1.000 | inside=true | centered=true | margins=92.1,92.1,208.6,208.6 | numbered=17 consecutive=true statusAtBottom=true
webkit | w=770 | vim | pty=200x60 | grid=200x60 | label="200x60 · 54%" | scale=0.540 | inside=true | centered=true | margins=0.1,0.1,145.7,145.7 | numbered=58 consecutive=true statusAtBottom=true
webkit | w=770 | vim | pty=60x20 | grid=60x20 | label="60x20" | scale=1.000 | inside=true | centered=true | margins=160.6,160.6,238.6,238.6 | numbered=12 consecutive=true statusAtBottom=true
webkit | w=770 | inkish | pty=120x40 | grid=120x40 | label="120x40 · 89%" | scale=0.894 | inside=true | centered=true | margins=0.1,0.1,120.5,120.5 | boxTop=ok
webkit | w=770 | inkish | pty=80x24 | grid=80x24 | label="80x24" | scale=1.000 | inside=true | centered=true | margins=92.1,92.1,208.6,208.6 | boxTop=ok
webkit | w=770 | inkish | pty=200x60 | grid=200x60 | label="200x60 · 54%" | scale=0.540 | inside=true | centered=true | margins=0.1,0.1,145.7,145.7 | boxTop=ok
webkit | w=770 | inkish | pty=60x20 | grid=60x20 | label="60x20" | scale=1.000 | inside=true | centered=true | margins=160.6,160.6,238.6,238.6 | boxTop=ok
webkit | w=1280 | vim | pty=120x40 | grid=120x40 | label="120x40" | scale=1.000 | inside=true | centered=true | margins=210.6,210.6,88.6,88.6 | numbered=38 consecutive=true statusAtBottom=true
webkit | w=1280 | vim | pty=80x24 | grid=80x24 | label="80x24" | scale=1.000 | inside=true | centered=true | margins=347.1,347.1,208.6,208.6 | numbered=17 consecutive=true statusAtBottom=true
webkit | w=1280 | vim | pty=200x60 | grid=200x60 | label="200x60 · 86%" | scale=0.863 | inside=true | centered=true | margins=31.2,31.2,0.1,0.1 | numbered=58 consecutive=true statusAtBottom=true
webkit | w=1280 | vim | pty=60x20 | grid=60x20 | label="60x20" | scale=1.000 | inside=true | centered=true | margins=415.6,415.6,238.6,238.6 | numbered=12 consecutive=true statusAtBottom=true
webkit | w=1280 | inkish | pty=120x40 | grid=120x40 | label="120x40" | scale=1.000 | inside=true | centered=true | margins=210.6,210.6,88.6,88.6 | boxTop=ok
webkit | w=1280 | inkish | pty=80x24 | grid=80x24 | label="80x24" | scale=1.000 | inside=true | centered=true | margins=347.1,347.1,208.6,208.6 | boxTop=ok
webkit | w=1280 | inkish | pty=200x60 | grid=200x60 | label="200x60 · 86%" | scale=0.863 | inside=true | centered=true | margins=31.2,31.2,0.1,0.1 | boxTop=ok
webkit | w=1280 | inkish | pty=60x20 | grid=60x20 | label="60x20" | scale=1.000 | inside=true | centered=true | margins=415.6,415.6,238.6,238.6 | boxTop=ok
```

</details>

<details>
<summary>実装後: t3 / t3b / t6 / t7</summary>

```text
--- t3 chromium
chromium | 1000 | normal | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy-13 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | 1000 | normal-noscroll | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | 1000 | alt | swipe-up: 39B ↓×13 vy+0 page0 hpan0 | swipe-down: 39B ↑×13 vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | 1002 | normal | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy-13 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | 1002 | normal-noscroll | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | 1002 | alt | swipe-up: 39B ↓×13 vy+0 page0 hpan0 | swipe-down: 39B ↑×13 vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | 1003 | normal | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy-13 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | 1003 | normal-noscroll | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | 1003 | alt | swipe-up: 39B ↓×13 vy+0 page0 hpan0 | swipe-down: 39B ↑×13 vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | none | normal | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy-13 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | none | normal-noscroll | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
chromium | none | alt | swipe-up: 39B ↓×13 vy+0 page0 hpan0 | swipe-down: 39B ↑×13 vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
--- t3 webkit
webkit | 1000 | normal | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy-13 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | 1000 | normal-noscroll | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | 1000 | alt | swipe-up: 39B ↓×13 vy+0 page0 hpan0 | swipe-down: 39B ↑×13 vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | 1002 | normal | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy-13 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | 1002 | normal-noscroll | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | 1002 | alt | swipe-up: 39B ↓×13 vy+0 page0 hpan0 | swipe-down: 39B ↑×13 vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | 1003 | normal | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy-13 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | 1003 | normal-noscroll | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | 1003 | alt | swipe-up: 39B ↓×13 vy+0 page0 hpan0 | swipe-down: 39B ↑×13 vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | none | normal | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy-13 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | none | normal-noscroll | swipe-up: 0B vy+0 page0 hpan0 | swipe-down: 0B vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
webkit | none | alt | swipe-up: 39B ↓×13 vy+0 page0 hpan0 | swipe-down: 39B ↑×13 vy+0 page0 hpan0 | swipe-left: 0B vy+0 page0 hpan0 | tap: 0B vy+0 page0 hpan0 focus | longpress: 0B vy+0 page0 hpan0 focus
--- t3b
none | alt-decckm-swipe-up | finger=-200px (-13.12 cells, cellH=15.2) | vy+0 | CSI A/B=0 | SS3 A/B=13 | mouse=0 | focus=false
none | normal-small-steps-down | finger=150px (9.84 cells, cellH=15.2) | vy-9 | CSI A/B=0 | SS3 A/B=0 | mouse=0 | focus=false
none | normal-down-then-up | finger=100px (6.56 cells, cellH=15.2) | vy-7 | CSI A/B=0 | SS3 A/B=0 | mouse=0 | focus=false
none | alt-small-steps-down | finger=150px (9.84 cells, cellH=15.2) | vy+0 | CSI A/B=9 | SS3 A/B=0 | mouse=0 | focus=false
none | normal-swipe-down-while-streaming | finger=200px (13.12 cells, cellH=15.2) | vy-12 | CSI A/B=0 | SS3 A/B=0 | mouse=0 | focus=false
none | alt-swipe-up-while-streaming | finger=-200px (-13.12 cells, cellH=15.2) | vy+0 | CSI A/B=13 | SS3 A/B=0 | mouse=0 | focus=false
none | tap-while-streaming(1000) | finger=0px (0.00 cells, cellH=15.2) | vy+2 | CSI A/B=0 | SS3 A/B=0 | mouse=0 | focus=true
--- t6
chromium no-auto-refetch screens at 1s=1 at 31s=1 OK
chromium reconnect-on-show while blocked: "ws: reconnecting in 8s…" reconnected after 3ms opens=2
chromium bfcache(pagehide/pageshow persisted, 合成 event) after pagehide: "ws: disconnected (code=1005)" opens=1 after pageshow: "ws: connected" opens=2
chromium old-daemon leader=true pty=123x32 {"grid":"123x32","label":"123x32","notice":null}
chromium old-daemon leader=false pty=120x40 {"grid":"80x24","label":"80x24","notice":"この session の daemon は PTY の寸法を知らせない版のため、leader でないこの画面は寸法が実際と違うと崩れます。端末で hyoui upgrade t6-chromium-old-false を実行して daemon を更新してください。"}
webkit no-auto-refetch screens at 1s=1 at 31s=1 OK
webkit reconnect-on-show while blocked: "ws: reconnecting in 8s…" reconnected after 55ms opens=2
webkit bfcache(pagehide/pageshow persisted, 合成 event) after pagehide: "ws: disconnected (code=1005)" opens=1 after pageshow: "ws: connected" opens=2
webkit old-daemon leader=true pty=123x32 {"grid":"123x32","label":"123x32","notice":null}
webkit old-daemon leader=false pty=120x40 {"grid":"80x24","label":"80x24","notice":"この session の daemon は PTY の寸法を知らせない版のため、leader でないこの画面は寸法が実際と違うと崩れます。端末で hyoui upgrade t6-webkit-old-false を実行して daemon を更新してください。"}
--- t7
chromium | leader | mouse=none | scale=1.000 | tap-plain: open1 mouseReports=0 | tap-osc8: open1 mouseReports=0 | tap-text: open0 mouseReports=0 | keys="xy\r"
chromium | leader | mouse=1003 | scale=1.000 | tap-plain: open1 mouseReports=0 | tap-osc8: open1 mouseReports=0 | tap-text: open0 mouseReports=0 | keys="xy\r"
chromium | scaled | mouse=none | scale=0.281 | tap-plain: open1 mouseReports=0 | tap-osc8: open1 mouseReports=0 | tap-text: open0 mouseReports=0 | keys="xy\r"
chromium | scaled | mouse=1003 | scale=0.281 | tap-plain: open1 mouseReports=0 | tap-osc8: open1 mouseReports=0 | tap-text: open0 mouseReports=0 | keys="xy\r"
webkit | leader | mouse=none | scale=1.000 | tap-plain: open2 mouseReports=0 | tap-osc8: open2 mouseReports=0 | tap-text: open0 mouseReports=0 | keys="xy\r"
webkit | leader | mouse=1003 | scale=1.000 | tap-plain: open2 mouseReports=0 | tap-osc8: open2 mouseReports=0 | tap-text: open0 mouseReports=0 | keys="xy\r"
webkit | scaled | mouse=none | scale=0.267 | tap-plain: open2 mouseReports=0 | tap-osc8: open2 mouseReports=0 | tap-text: open0 mouseReports=0 | keys="xy\r"
webkit | scaled | mouse=1003 | scale=0.267 | tap-plain: open2 mouseReports=0 | tap-osc8: open2 mouseReports=0 | tap-text: open0 mouseReports=0 | keys="xy\r"
```

</details>

<details>
<summary>実装後: t1 / t1b / t1c / t1d</summary>

```text
--- t1 (全 120 行)
chromium | vim | display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | pane-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | none | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | none | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | load-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | load-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | load-zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | load-zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | less | display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | pane-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | none | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | none | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | load-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | load-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | load-zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | load-zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | bash | display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
chromium | bash | display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
chromium | bash | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
chromium | bash | pane-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
chromium | bash | zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
chromium | bash | zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
chromium | bash | none | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
chromium | bash | none | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
chromium | bash | load-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
chromium | bash | load-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
chromium | bash | load-zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
chromium | bash | load-zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
chromium | inkish | display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
chromium | inkish | display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
chromium | inkish | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
chromium | inkish | pane-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
chromium | inkish | zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
chromium | inkish | zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
chromium | inkish | none | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
chromium | inkish | none | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
chromium | inkish | load-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
chromium | inkish | load-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
chromium | inkish | load-zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
chromium | inkish | load-zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
chromium | python | display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
chromium | python | display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
chromium | python | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
chromium | python | pane-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
chromium | python | zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
chromium | python | zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
chromium | python | none | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
chromium | python | none | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
chromium | python | load-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
chromium | python | load-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
chromium | python | load-zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
chromium | python | load-zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
webkit | vim | display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | pane-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | none | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | none | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | load-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | load-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | load-zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | vim | load-zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
webkit | less | display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | pane-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | none | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | none | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | load-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | load-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | load-zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | less | load-zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
webkit | bash | display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
webkit | bash | display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
webkit | bash | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
webkit | bash | pane-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
webkit | bash | zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
webkit | bash | zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
webkit | bash | none | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
webkit | bash | none | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
webkit | bash | load-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
webkit | bash | load-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
webkit | bash | load-zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top=" 282 ─┼─ ▀▄█ あいう" | OK
webkit | bash | load-zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="10" | OK
webkit | inkish | display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
webkit | inkish | display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
webkit | inkish | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
webkit | inkish | pane-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
webkit | inkish | zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
webkit | inkish | zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
webkit | inkish | none | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
webkit | inkish | none | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
webkit | inkish | load-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
webkit | inkish | load-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
webkit | inkish | load-zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="● history  74 ─ " | OK
webkit | inkish | load-zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="xxxxxxx" | OK
webkit | python | display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
webkit | python | display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
webkit | python | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
webkit | python | pane-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
webkit | python | zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
webkit | python | zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
webkit | python | none | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
webkit | python | none | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
webkit | python | load-display | 1200x800 | hiddenResizes=[] | afterResizes=[169x51] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
webkit | python | load-display | 560x360 | hiddenResizes=[] | afterResizes=[76x22] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
webkit | python | load-zero | 1200x800 | hiddenResizes=[169x51] | afterResizes=[] | grid=169x51 | pty=169x51 | proposal=169x51 | dom/buf mismatch=0 | atBottom=true | top="12 ─────────────" | OK
webkit | python | load-zero | 560x360 | hiddenResizes=[76x22] | afterResizes=[] | grid=76x22 | pty=76x22 | proposal=76x22 | dom/buf mismatch=0 | atBottom=true | top="41 ─────────────" | OK
--- t1b
chromium | freeze | vim | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=0 | nav= | events=pageshow:persisted=false:visible
chromium | freeze | bash | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=0 | nav= | events=pageshow:persisted=false:visible
chromium | freeze | inkish | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=0 | nav= | events=pageshow:persisted=false:visible
chromium | dpr | vim | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=0 | nav= | events=pageshow:persisted=false:visible
chromium | dpr | bash | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=0 | nav= | events=pageshow:persisted=false:visible
chromium | dpr | inkish | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=0 | nav= | events=pageshow:persisted=false:visible
chromium | bfcache | vim | before=123x32 | resizes=[181x52,181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=1 | nav=back_forward | events=pageshow:persisted=false:visible,pageshow:persisted=false:visible,pageshow:persisted=false:visible
chromium | bfcache | bash | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=1 | nav=back_forward | events=pageshow:persisted=false:visible,pageshow:persisted=false:visible,pageshow:persisted=false:visible
chromium | bfcache | inkish | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=1 | nav=back_forward | events=pageshow:persisted=false:visible,pageshow:persisted=false:visible,pageshow:persisted=false:visible
webkit | bfcache | vim | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=1 | nav=back_forward | events=pageshow:persisted=false:visible,pagehide:persisted=false:visible,visibilitychange:hidden,pageshow:persisted=false:visible,pagehide:persisted=false:visible,visibilitychange:hidden,pageshow:persisted=false:visible
webkit | bfcache | bash | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=1 | nav=back_forward | events=pageshow:persisted=false:visible,pagehide:persisted=false:visible,visibilitychange:hidden,pageshow:persisted=false:visible,pagehide:persisted=false:visible,visibilitychange:hidden,pageshow:persisted=false:visible
webkit | bfcache | inkish | before=123x32 | resizes=[181x52] | pty=181x52 | grid=181x52 | proposal=181x52 | cell=6.85x15.00 | atBottom=true | dom/buf=0 | ws=ws: connected | screens=1 | nav=back_forward | events=pageshow:persisted=false:visible,pagehide:persisted=false:visible,visibilitychange:hidden,pageshow:persisted=false:visible,pagehide:persisted=false:visible,visibilitychange:hidden,pageshow:persisted=false:visible
--- t1c
chromium none before vy=224/base=264 atBottom=false after vy=211/base=251 atBottom=false top=" 211 ─┼─ ▀▄█"
chromium display before vy=224/base=264 atBottom=false after vy=211/base=251 atBottom=false top=" 211 ─┼─ ▀▄█"
chromium zero before vy=224/base=264 atBottom=false after vy=211/base=251 atBottom=false top=" 211 ─┼─ ▀▄█"
webkit none before vy=224/base=264 atBottom=false after vy=211/base=251 atBottom=false top=" 211 ─┼─ ▀▄█"
webkit display before vy=224/base=264 atBottom=false after vy=211/base=251 atBottom=false top=" 211 ─┼─ ▀▄█"
webkit zero before vy=224/base=264 atBottom=false after vy=211/base=251 atBottom=false top=" 211 ─┼─ ▀▄█"
--- t1d
none chromium resizes while hidden=[] after visible=[184x58] grid=184x58 proposal=184x58 atBottom=true
none webkit resizes while hidden=[] after visible=[184x58] grid=184x58 proposal=184x58 atBottom=true
```

</details>

<details>
<summary>実装前: T1 の NG 行 (現行の session.js、t1.mjs expose)</summary>

```text
chromium | vim | zero | 1200x800 | hiddenResizes=[2x2,2x2,167x52,171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | zero | 560x360 | hiddenResizes=[2x2,2x2,76x23,77x23] | afterResizes=[] | grid=77x23 | pty=77x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | load-zero | 1200x800 | hiddenResizes=[2x2,167x52,171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | vim | load-zero | 560x360 | hiddenResizes=[2x2,76x23,77x23] | afterResizes=[] | grid=77x23 | pty=77x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | OK
chromium | less | zero | 1200x800 | hiddenResizes=[2x2,2x2,167x52,171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | zero | 560x360 | hiddenResizes=[2x2,2x2,76x23,77x23] | afterResizes=[] | grid=77x23 | pty=77x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | load-zero | 1200x800 | hiddenResizes=[2x2,167x52,171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | less | load-zero | 560x360 | hiddenResizes=[2x2,76x23,77x23] | afterResizes=[] | grid=77x23 | pty=77x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | OK
chromium | bash | zero | 1200x800 | hiddenResizes=[2x2,2x2,167x52,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top=" 281 ─┼─ ▀▄█ あいう" | NG
chromium | bash | zero | 560x360 | hiddenResizes=[2x2,2x2,76x23,77x23] | afterResizes=[] | grid=77x23 | pty=77x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="9" | OK
chromium | bash | load-zero | 1200x800 | hiddenResizes=[2x2,167x52,171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top=" 281 ─┼─ ▀▄█ あいう" | OK
chromium | bash | load-zero | 560x360 | hiddenResizes=[2x2,76x23,77x23] | afterResizes=[] | grid=77x23 | pty=77x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="9" | OK
chromium | inkish | zero | 1200x800 | hiddenResizes=[2x2,2x2,167x52,171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="● history  83 ─ " | OK
chromium | inkish | zero | 560x360 | hiddenResizes=[2x2,2x2,76x23,77x23] | afterResizes=[] | grid=77x23 | pty=77x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="● history 115 ─ " | OK
chromium | inkish | load-zero | 1200x800 | hiddenResizes=[2x2,167x52,171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="● history  83 ─ " | OK
chromium | inkish | load-zero | 560x360 | hiddenResizes=[2x2,76x23,77x23] | afterResizes=[] | grid=77x23 | pty=77x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="● history 115 ─ " | OK
chromium | python | zero | 1200x800 | hiddenResizes=[2x2,2x2,167x52,171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="11 ─────────────" | OK
chromium | python | zero | 560x360 | hiddenResizes=[2x2,2x2,76x23,77x23] | afterResizes=[] | grid=77x23 | pty=77x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="40 ─────────────" | OK
chromium | python | load-zero | 1200x800 | hiddenResizes=[2x2,167x52,171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="11 ─────────────" | OK
chromium | python | load-zero | 560x360 | hiddenResizes=[2x2,76x23,77x23] | afterResizes=[] | grid=77x23 | pty=77x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="40 ─────────────" | OK
webkit | vim | zero | 1200x800 | hiddenResizes=[2x2,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | NG
webkit | vim | zero | 560x360 | hiddenResizes=[2x2,76x23] | afterResizes=[] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | NG
webkit | vim | load-display | 1200x800 | hiddenResizes=[2x2] | afterResizes=[167x52] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | NG
webkit | vim | load-display | 560x360 | hiddenResizes=[2x2] | afterResizes=[76x23] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | NG
webkit | vim | load-zero | 1200x800 | hiddenResizes=[2x2,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | NG
webkit | vim | load-zero | 560x360 | hiddenResizes=[2x2,76x23] | afterResizes=[] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="  1    1 ─┼─ ▀▄█" | NG
webkit | less | display | 1200x800 | hiddenResizes=[] | afterResizes=[171x52] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top="   1 ─┼─ ▀▄█ あいう" | NG
webkit | less | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[171x52] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top="   1 ─┼─ ▀▄█ あいう" | NG
webkit | less | zero | 1200x800 | hiddenResizes=[2x2,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top="   1 ─┼─ ▀▄█ あいう" | NG
webkit | less | zero | 560x360 | hiddenResizes=[2x2,76x23] | afterResizes=[] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=false | top="  15 ─┼─ ▀▄█ あいう" | NG
webkit | less | none | 1200x800 | hiddenResizes=[171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top="   1 ─┼─ ▀▄█ あいう" | NG
webkit | less | load-display | 1200x800 | hiddenResizes=[2x2] | afterResizes=[167x52] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | NG
webkit | less | load-display | 560x360 | hiddenResizes=[2x2] | afterResizes=[76x23] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | NG
webkit | less | load-zero | 1200x800 | hiddenResizes=[2x2,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | NG
webkit | less | load-zero | 560x360 | hiddenResizes=[2x2,76x23] | afterResizes=[] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="   1 ─┼─ ▀▄█ あいう" | NG
webkit | bash | display | 1200x800 | hiddenResizes=[] | afterResizes=[171x52] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top=" 268 ─┼─ ▀▄█ あいう" | NG
webkit | bash | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[171x52] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top=" 268 ─┼─ ▀▄█ あいう" | NG
webkit | bash | zero | 1200x800 | hiddenResizes=[2x2,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top="e 242 xxxxxxxxxx" | NG
webkit | bash | zero | 560x360 | hiddenResizes=[2x2,76x23] | afterResizes=[] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=false | top=" 255 ─┼─ ▀▄█ あいう" | NG
webkit | bash | none | 1200x800 | hiddenResizes=[171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top=" 237 ─┼─ ▀▄█ あいう" | NG
webkit | bash | load-display | 1200x800 | hiddenResizes=[2x2] | afterResizes=[167x52] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top=" 283 ─┼─ ▀▄█ あいう" | NG
webkit | bash | load-display | 560x360 | hiddenResizes=[2x2] | afterResizes=[76x23] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="10" | NG
webkit | bash | load-zero | 1200x800 | hiddenResizes=[2x2,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top=" 281 ─┼─ ▀▄█ あいう" | NG
webkit | bash | load-zero | 560x360 | hiddenResizes=[2x2,76x23] | afterResizes=[] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="9" | NG
webkit | inkish | display | 1200x800 | hiddenResizes=[] | afterResizes=[171x52] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top="● history  60 ─ " | NG
webkit | inkish | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[171x52] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top="● history  60 ─ " | NG
webkit | inkish | zero | 1200x800 | hiddenResizes=[2x2,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top="xxxxxxxxxxxxxx" | NG
webkit | inkish | zero | 560x360 | hiddenResizes=[2x2,76x23] | afterResizes=[] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=false | top="● history  64 ─ " | NG
webkit | inkish | none | 1200x800 | hiddenResizes=[171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top="● history  60 ─ " | NG
webkit | inkish | load-display | 1200x800 | hiddenResizes=[2x2] | afterResizes=[167x52] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="● history  84 ─ " | NG
webkit | inkish | load-display | 560x360 | hiddenResizes=[2x2] | afterResizes=[76x23] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="● history 116 ─ " | NG
webkit | inkish | load-zero | 1200x800 | hiddenResizes=[2x2,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="● history  84 ─ " | NG
webkit | inkish | load-zero | 560x360 | hiddenResizes=[2x2,76x23] | afterResizes=[] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="● history 116 ─ " | NG
webkit | python | display | 1200x800 | hiddenResizes=[] | afterResizes=[171x52] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top=">>> for i in ran" | NG
webkit | python | pane-display | 1200x800 | hiddenResizes=[] | afterResizes=[171x52] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top=">>> for i in ran" | NG
webkit | python | zero | 1200x800 | hiddenResizes=[2x2,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top=">>> for i in ran" | NG
webkit | python | zero | 560x360 | hiddenResizes=[2x2,76x23] | afterResizes=[] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=false | top="14 ─────────────" | NG
webkit | python | none | 1200x800 | hiddenResizes=[171x52] | afterResizes=[] | grid=171x52 | pty=171x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=false | top=">>> for i in ran" | NG
webkit | python | load-display | 1200x800 | hiddenResizes=[2x2] | afterResizes=[167x52] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="33 ─────────────" | NG
webkit | python | load-display | 560x360 | hiddenResizes=[2x2] | afterResizes=[76x23] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="i\" | NG
webkit | python | load-zero | 1200x800 | hiddenResizes=[2x2,167x52] | afterResizes=[] | grid=167x52 | pty=167x52 | proposal=171x52 | dom/buf mismatch=0 | atBottom=true | top="11 ─────────────" | NG
webkit | python | load-zero | 560x360 | hiddenResizes=[2x2,76x23] | afterResizes=[] | grid=76x23 | pty=76x23 | proposal=77x23 | dom/buf mismatch=0 | atBottom=true | top="40 ─────────────" | NG
```

</details>

<details>
<summary>実装前: T2 の方式比較 (t2.mjs / t2-sweep.mjs)</summary>

```text
chromium fontSize -> cell 13:6.850x15.00 8:4.225x9.00 6:3.163x6.00 5:2.625x6.00 4:2.125x5.00 3.5:1.850x4.00 3:1.600x4.00 2.5:1.313x3.00 2:1.063x2.00 1.5:0.787x1.00 1:0.537x1.00
chromium | 80x24->1200x800 | font | fs=13(0it) | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.135@{"r":8,"c":79,"ch":"│","left":79.14} | right=80.14/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 80x24->1200x800 | zoom | fs=13 | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.135@{"r":8,"c":79,"ch":"│","left":79.14} | right=80.14/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 80x24->1200x800 | scale | fs=13 | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.135@{"r":8,"c":79,"ch":"│","left":79.14} | right=80.14/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 80x24->1200x800 | scale-fixed | fs=13 | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.135@{"r":8,"c":79,"ch":"│","left":79.14} | right=80.14/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 120x40->600x400 | font | fs=8.66(0it) | scale=0.667 | screen=548.0x400.0 | fits=true | margins=26.0,26.0 / 0.0,0.0 | glyphDev=0.114@{"r":2,"c":119,"ch":"│","left":119.11} | right=120.12/120 | rowOverflow=0 | checked=428 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 120x40->600x400 | zoom | fs=13 | scale=0.667 | screen=547.3x400.0 | fits=true | margins=26.3,26.3 / 0.0,0.0 | glyphDev=0.329@{"r":3,"c":119,"ch":"│","left":119.33} | right=120.33/120 | rowOverflow=1 | checked=428 | mouse=[ok,119,0->79,0,0,39->0,26,119,39->79,26,60,20->40,13] | sel=" " | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 120x40->600x400 | scale | fs=13 | scale=0.667 | screen=547.3x400.0 | fits=true | margins=26.3,26.3 / 0.0,0.0 | glyphDev=0.205@{"r":8,"c":119,"ch":"│","left":119.21} | right=120.21/120 | rowOverflow=0 | checked=428 | mouse=[ok,119,0->79,0,0,39->0,26,119,39->79,26,60,20->40,13] | sel=" " | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 120x40->600x400 | scale-fixed | fs=13 | scale=0.667 | screen=547.3x400.0 | fits=true | margins=26.3,26.3 / 0.0,0.0 | glyphDev=0.205@{"r":8,"c":119,"ch":"│","left":119.21} | right=120.21/120 | rowOverflow=0 | checked=428 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 100x30->700x300 | font | fs=8.66(0it) | scale=0.667 | screen=456.0x300.0 | fits=true | margins=122.0,122.0 / 0.0,0.0 | glyphDev=0.095@{"r":2,"c":99,"ch":"│","left":99.1} | right=100.1/100 | rowOverflow=0 | checked=368 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 100x30->700x300 | zoom | fs=13 | scale=0.667 | screen=456.0x300.0 | fits=true | margins=122.0,122.0 / 0.0,0.0 | glyphDev=0.311@{"r":3,"c":99,"ch":"│","left":99.31} | right=100.32/100 | rowOverflow=1 | checked=368 | mouse=[ok,99,0->66,0,0,29->0,19,99,29->66,19,50,15->33,10] | sel=" " | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 100x30->700x300 | scale | fs=13 | scale=0.667 | screen=456.0x300.0 | fits=true | margins=122.0,122.0 / 0.0,0.0 | glyphDev=0.171@{"r":8,"c":99,"ch":"│","left":99.17} | right=100.18/100 | rowOverflow=0 | checked=368 | mouse=[ok,99,0->66,0,0,29->0,19,99,29->66,19,50,15->33,10] | sel=" " | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 100x30->700x300 | scale-fixed | fs=13 | scale=0.667 | screen=456.0x300.0 | fits=true | margins=122.0,122.0 / 0.0,0.0 | glyphDev=0.171@{"r":8,"c":99,"ch":"│","left":99.17} | right=100.18/100 | rowOverflow=0 | checked=368 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 200x60->390x600 | font | fs=3.7(0it) | scale=0.285 | screen=388.0x240.0 | fits=true | margins=1.0,1.0 / 180.0,180.0 | glyphDev=1.411@{"r":8,"c":199,"ch":"│","left":200.41} | right=201.43/200 | rowOverflow=60 | checked=628 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 200x60->390x600 | zoom | fs=13 | scale=0.285 | screen=390.0x256.4 | fits=true | margins=0.0,0.0 / 171.8,171.8 | glyphDev=0.832@{"r":3,"c":199,"ch":"│","left":199.83} | right=200.84/200 | rowOverflow=1 | checked=628 | mouse=[ok,199,0->56,0,0,59->0,16,199,59->56,16,100,30->28,8] | sel=" ▀▄" | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 200x60->390x600 | scale | fs=13 | scale=0.285 | screen=390.0x256.4 | fits=true | margins=0.0,0.0 / 171.8,171.8 | glyphDev=0.34@{"r":8,"c":199,"ch":"│","left":199.34} | right=200.34/200 | rowOverflow=60 | checked=628 | mouse=[ok,199,0->56,0,0,59->0,16,199,59->56,16,100,30->28,8] | sel=" ▀▄" | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 200x60->390x600 | scale-fixed | fs=13 | scale=0.285 | screen=390.0x256.4 | fits=true | margins=0.0,0.0 / 171.8,171.8 | glyphDev=0.34@{"r":8,"c":199,"ch":"│","left":199.34} | right=200.34/200 | rowOverflow=60 | checked=628 | mouse=[ok,ok,ok,ok,100,30->99,30] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit fontSize -> cell 13:6.850x15.00 8:4.225x9.00 6:3.163x6.00 5:2.625x6.00 4:2.125x5.00 3.5:1.850x4.00 3:1.600x4.00 2.5:1.313x3.00 2:1.063x2.00 1.5:0.787x1.00 1:0.537x1.00
webkit | 80x24->1200x800 | font | fs=13(0it) | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.358@{"r":0,"c":77,"ch":"─","left":76.64} | right=79.83/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 80x24->1200x800 | zoom | fs=13 | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.358@{"r":0,"c":77,"ch":"─","left":76.64} | right=79.83/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 80x24->1200x800 | scale | fs=13 | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.358@{"r":0,"c":77,"ch":"─","left":76.64} | right=79.83/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 80x24->1200x800 | scale-fixed | fs=13 | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.358@{"r":0,"c":77,"ch":"─","left":76.64} | right=79.83/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 120x40->600x400 | font | fs=8.66(0it) | scale=0.667 | screen=548.0x400.0 | fits=true | margins=26.0,26.0 / 0.0,0.0 | glyphDev=0.896@{"r":8,"c":119,"ch":"│","left":118.1} | right=119.38/120 | rowOverflow=0 | checked=428 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 120x40->600x400 | zoom | fs=13 | scale=0.667 | screen=547.3x400.0 | fits=true | margins=26.3,26.3 / 0.0,0.0 | glyphDev=0.72@{"r":3,"c":119,"ch":"│","left":118.28} | right=119.72/120 | rowOverflow=0 | checked=428 | mouse=[ok,119,0->79,0,0,39->0,26,119,39->79,26,60,20->40,13] | sel=" " | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 120x40->600x400 | scale | fs=13 | scale=0.667 | screen=547.3x400.0 | fits=true | margins=26.3,26.3 / 0.0,0.0 | glyphDev=0.462@{"r":0,"c":119,"ch":"┐","left":118.54} | right=119.71/120 | rowOverflow=0 | checked=428 | mouse=[ok,119,0->79,0,0,39->0,26,119,39->79,26,60,20->40,13] | sel=" " | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 120x40->600x400 | scale-fixed | fs=13 | scale=0.667 | screen=547.3x400.0 | fits=true | margins=26.3,26.3 / 0.0,0.0 | glyphDev=0.462@{"r":0,"c":119,"ch":"┐","left":118.54} | right=119.71/120 | rowOverflow=0 | checked=428 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 100x30->700x300 | font | fs=8.66(0it) | scale=0.667 | screen=456.0x300.0 | fits=true | margins=122.0,122.0 / 0.0,0.0 | glyphDev=0.754@{"r":0,"c":99,"ch":"┐","left":98.25} | right=99.49/100 | rowOverflow=0 | checked=368 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 100x30->700x300 | zoom | fs=13 | scale=0.667 | screen=456.0x300.0 | fits=true | margins=122.0,122.0 / 0.0,0.0 | glyphDev=0.648@{"r":3,"c":99,"ch":"│","left":98.35} | right=99.77/100 | rowOverflow=0 | checked=368 | mouse=[ok,99,0->66,0,0,29->0,19,99,29->66,19,50,15->33,10] | sel=" " | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 100x30->700x300 | scale | fs=13 | scale=0.667 | screen=456.0x300.0 | fits=true | margins=122.0,122.0 / 0.0,0.0 | glyphDev=0.425@{"r":8,"c":99,"ch":"│","left":98.57} | right=99.77/100 | rowOverflow=0 | checked=368 | mouse=[ok,99,0->66,0,0,29->0,19,99,29->66,19,50,15->33,10] | sel=" " | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 100x30->700x300 | scale-fixed | fs=13 | scale=0.667 | screen=456.0x300.0 | fits=true | margins=122.0,122.0 / 0.0,0.0 | glyphDev=0.425@{"r":8,"c":99,"ch":"│","left":98.57} | right=99.77/100 | rowOverflow=0 | checked=368 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 200x60->390x600 | font | fs=3.7(0it) | scale=0.285 | screen=388.0x240.0 | fits=true | margins=1.0,1.0 / 180.0,180.0 | glyphDev=2.247@{"r":0,"c":194,"ch":"─","left":191.75} | right=198.39/200 | rowOverflow=0 | checked=628 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 200x60->390x600 | zoom | fs=13 | scale=0.285 | screen=390.0x256.4 | fits=true | margins=0.0,0.0 / 171.8,171.8 | glyphDev=1.077@{"r":0,"c":198,"ch":"─","left":196.92} | right=199.69/200 | rowOverflow=0 | checked=628 | mouse=[ok,199,0->56,0,0,59->0,16,199,59->56,16,100,30->28,8] | sel=" ▀▄" | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 200x60->390x600 | scale | fs=13 | scale=0.285 | screen=390.0x256.4 | fits=true | margins=0.0,0.0 / 171.8,171.8 | glyphDev=0.703@{"r":8,"c":199,"ch":"│","left":198.3} | right=199.48/200 | rowOverflow=0 | checked=628 | mouse=[ok,199,0->56,0,0,59->0,16,199,59->56,16,100,30->28,8] | sel=" ▀▄" | link=hover=false away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 200x60->390x600 | scale-fixed | fs=13 | scale=0.285 | screen=390.0x256.4 | fits=true | margins=0.0,0.0 / 171.8,171.8 | glyphDev=0.703@{"r":8,"c":199,"ch":"│","left":198.3} | right=199.48/200 | rowOverflow=0 | checked=628 | mouse=[ok,ok,ok,ok,100,30->99,30] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
--- font-int
chromium | 80x24->1200x800 | font-int | fs=13(0it) | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.135@{"r":8,"c":79,"ch":"│","left":79.14} | right=80.14/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | ta=20,8 cur=20,8
chromium | 120x40->600x400 | font-int | fs=8(0it) | scale=0.667 | screen=506.0x360.0 | fits=true | margins=47.0,47.0 / 20.0,20.0 | glyphDev=0.003@{"r":0,"c":38,"ch":"─","left":38} | right=120.01/120 | rowOverflow=0 | checked=428 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | ta=20,8 cur=20,8
chromium | 100x30->700x300 | font-int | fs=8(0it) | scale=0.667 | screen=422.0x270.0 | fits=true | margins=139.0,139.0 / 15.0,15.0 | glyphDev=0.005@{"r":3,"c":9,"ch":"e","left":9} | right=100.01/100 | rowOverflow=0 | checked=368 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | ta=20,8 cur=20,8
chromium | 200x60->390x600 | font-int | fs=3(0it) | scale=0.285 | screen=319.0x240.0 | fits=true | margins=35.5,35.5 / 180.0,180.0 | glyphDev=1.469@{"r":0,"c":199,"ch":"┐","left":197.53} | right=198.78/200 | rowOverflow=0 | checked=628 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | ta=19.99,8 cur=20,8
webkit | 80x24->1200x800 | font-int | fs=13(0it) | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.358@{"r":0,"c":77,"ch":"─","left":76.64} | right=79.83/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | ta=20,8 cur=20,8
webkit | 120x40->600x400 | font-int | fs=8(0it) | scale=0.667 | screen=506.0x360.0 | fits=true | margins=47.0,47.0 / 20.0,20.0 | glyphDev=0.237@{"r":0,"c":60,"ch":"─","left":59.76} | right=120/120 | rowOverflow=0 | checked=428 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | ta=20,8 cur=20,8
webkit | 100x30->700x300 | font-int | fs=8(0it) | scale=0.667 | screen=422.0x270.0 | fits=true | margins=139.0,139.0 / 15.0,15.0 | glyphDev=0.232@{"r":0,"c":9,"ch":"─","left":8.77} | right=100/100 | rowOverflow=0 | checked=368 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | ta=20,8 cur=20,8
webkit | 200x60->390x600 | font-int | fs=3(0it) | scale=0.285 | screen=319.0x240.0 | fits=true | margins=35.5,35.5 / 180.0,180.0 | glyphDev=2.031@{"r":0,"c":192,"ch":"─","left":189.97} | right=198.58/200 | rowOverflow=0 | checked=628 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | ta=19.99,8 cur=20,8
--- font-int ?rowspe=1
chromium | 80x24->1200x800 | font-int | fs=13(0it) | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.135@{"r":8,"c":79,"ch":"│","left":79.14} | right=80.14/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 120x40->600x400 | font-int | fs=8(0it) | scale=0.667 | screen=506.0x360.0 | fits=true | margins=47.0,47.0 / 20.0,20.0 | glyphDev=0.003@{"r":0,"c":38,"ch":"─","left":38} | right=120.01/120 | rowOverflow=0 | checked=428 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 100x30->700x300 | font-int | fs=8(0it) | scale=0.667 | screen=422.0x270.0 | fits=true | margins=139.0,139.0 / 15.0,15.0 | glyphDev=0.005@{"r":3,"c":9,"ch":"e","left":9} | right=100.01/100 | rowOverflow=0 | checked=368 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
chromium | 200x60->390x600 | font-int | fs=3(0it) | scale=0.285 | screen=319.0x240.0 | fits=true | margins=35.5,35.5 / 180.0,180.0 | glyphDev=1.469@{"r":0,"c":199,"ch":"┐","left":197.53} | right=198.78/200 | rowOverflow=0 | checked=628 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=19.99,8 cur=20,8
webkit | 80x24->1200x800 | font-int | fs=13(0it) | scale=1.000 | screen=548.0x360.0 | fits=true | margins=326.0,326.0 / 220.0,220.0 | glyphDev=0.358@{"r":0,"c":77,"ch":"─","left":76.64} | right=79.83/80 | rowOverflow=0 | checked=316 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 120x40->600x400 | font-int | fs=8(0it) | scale=0.667 | screen=506.0x360.0 | fits=true | margins=47.0,47.0 / 20.0,20.0 | glyphDev=0.237@{"r":0,"c":60,"ch":"─","left":59.76} | right=120/120 | rowOverflow=0 | checked=428 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 100x30->700x300 | font-int | fs=8(0it) | scale=0.667 | screen=422.0x270.0 | fits=true | margins=139.0,139.0 / 15.0,15.0 | glyphDev=0.232@{"r":0,"c":9,"ch":"─","left":8.77} | right=100/100 | rowOverflow=0 | checked=368 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=20,8 cur=20,8
webkit | 200x60->390x600 | font-int | fs=3(0it) | scale=0.285 | screen=319.0x240.0 | fits=true | margins=35.5,35.5 / 180.0,180.0 | glyphDev=2.031@{"r":0,"c":192,"ch":"─","left":189.97} | right=198.58/200 | rowOverflow=0 | checked=628 | mouse=[ok,ok,ok,ok,ok] | sel="cdefghijk" | link=hover=true away=false | clickFocus=true | ta=19.99,8 cur=20,8
--- t2-sweep (160x40、fontSize:最大ずれセル)
chromium dpr=1 fontSize:maxDevCells 3:1.176 4:1.169 5:0.708(ovf40) 6:0.396 7:0.169 8:0 9:0.132 10:0.237 11:0.323 12:0.392 13:0.272(ovf40) 8.5:0.486(ovf40) 9.75:0.455 11.3:0.262
chromium dpr=2 fontSize:maxDevCells 3:1.176 4:1.169 5:0.708(ovf40) 6:0.396 7:0.169 8:0 9:0.132 10:0.237 11:0.323 12:0.392 13:0.272(ovf40) 8.5:0.486(ovf40) 9.75:0.455 11.3:0.262
webkit dpr=1 fontSize:maxDevCells 3:1.765 4:1.588 5:1.476 6:1.485 7:1.441 8:0.23 9:0.332 10:0.408 11:0.473 12:0.522 13:0.575 8.5:0.818 9.75:0.624 11.3:0.403
webkit dpr=2 fontSize:maxDevCells 3:1.765 4:1.588 5:1.476 6:1.485 7:1.441 8:0.23 9:0.332 10:0.408 11:0.473 12:0.522 13:0.575 8.5:0.818 9.75:0.624 11.3:0.403
```

</details>

// session.js に当てる文字列パッチ。リポの session.js は書き換えず、server.ts が配信時に当てる。
// 各パッチは置換対象が見つからなければ throw する (= session.js が変わったら PoC が黙って素通りしない)。
function replaceOnce(src: string, from: string, to: string, name: string): string {
  const i = src.indexOf(from);
  if (i < 0 || src.indexOf(from, i + 1) >= 0) throw new Error(`variant ${name}: anchor not unique/found: ${from.slice(0, 60)}`);
  return src.slice(0, i) + to + src.slice(i + from.length);
}
export const variants: Record<string, (src: string) => string> = {
  // 観測専用 (挙動は変えない): fitAddon を露出し、proposeAndQueueResize の呼び出しを記録する。
  expose(src) {
    src = replaceOnce(src, "  window.__hyouiTerm = term;\n",
      "  window.__hyouiTerm = term;\n  window.__pocFit = fitAddon;\n  window.__pocFitLog = [];\n  try { term._core._charSizeService.onCharSizeChange(() => window.__pocFitLog.push({ t: Math.round(performance.now()), vis: document.visibilityState, charSize: `${term._core._charSizeService.width.toFixed(2)}x${term._core._charSizeService.height.toFixed(2)}` })); } catch (_e) {}\n", "expose");
    src = replaceOnce(src, "    if (!proposed || !Number.isFinite(proposed.cols) || !Number.isFinite(proposed.rows)) return;\n",
      "    if (!proposed || !Number.isFinite(proposed.cols) || !Number.isFinite(proposed.rows)) { window.__pocFitLog.push({ t: Math.round(performance.now()), vis: document.visibilityState, proposed: proposed ? `${proposed.cols}x${proposed.rows}` : String(proposed), sent: null }); return; }\n", "expose");
    src = replaceOnce(src, "    if (!force && cols === term.cols && rows === term.rows) return;\n",
      "    window.__pocFitLog.push({ t: Math.round(performance.now()), vis: document.visibilityState, proposed: `${proposed.cols}x${proposed.rows}`, sent: `${cols}x${rows}`, grid: `${term.cols}x${term.rows}`, cellW: term._core._renderService.dimensions.css.cell.width, sbw: term._core.viewport.scrollBarWidth, xtermW: getComputedStyle(term.element).width, termRect: (() => { const r = termEl.getBoundingClientRect(); return `${r.width}x${r.height}`; })() });\n    if (!force && cols === term.cols && rows === term.rows) return;\n", "expose");
    return src;
  },

  // F1: 枠が描画されていない (0 サイズ / display:none の iframe 内で content box が 0) 間と、
  // document が hidden の間は寸法を出さない。見えた時に測り直す。
  f1(src) {
    src = replaceOnce(src, "    let proposed;\n    try {\n      proposed = fitAddon.proposeDimensions();",
      `    if (document.visibilityState === 'hidden') return;
    {
      const cs = getComputedStyle(termEl);
      const w = termEl.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight);
      const h = termEl.clientHeight - parseFloat(cs.paddingTop) - parseFloat(cs.paddingBottom);
      if (!(w > 0 && h > 0)) { window.__pocFitLog?.push({ t: Math.round(performance.now()), skipped: \`content \${w}x\${h}\` }); return; }
    }
    let proposed;
    try {
      proposed = fitAddon.proposeDimensions();`, "f1");
    src = replaceOnce(src, "  window.addEventListener('resize', scheduleFit);\n",
      "  window.addEventListener('resize', scheduleFit);\n  document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'visible') scheduleFit(); });\n", "f1");
    return src;
  },
  // F2: 適用後に 1 回だけ測り直す (DOM renderer の css セル幅は round(cols*charW)/cols で cols に依存する)。
  f2(src) {
    src = replaceOnce(src, "          term.resize(target.cols, target.rows);\n          if (sizeEl) sizeEl.textContent = `${target.cols}x${target.rows}`;\n",
      "          term.resize(target.cols, target.rows);\n          if (sizeEl) sizeEl.textContent = `${target.cols}x${target.rows}`;\n          if (!target.settle) setTimeout(() => proposeAndQueueResize(false, true), 0);\n", "f2");
    src = replaceOnce(src, "  function proposeAndQueueResize(force) {", "  function proposeAndQueueResize(force, settle = false) {", "f2");
    src = replaceOnce(src, "    resizePending = { cols, rows };\n    drainResizeQueue();", "    resizePending = { cols, rows, settle };\n    drainResizeQueue();", "f2");
    return src;
  },
  // F3: 最下端に居たなら resize 後も最下端に留める (xterm 5.3 は rows 増加時に viewport が上へずれる)。
  f3(src) {
    return replaceOnce(src, "          term.resize(target.cols, target.rows);\n",
      "          const pocBuf = term.buffer.active;\n          const pocPinned = pocBuf.viewportY === pocBuf.baseY;\n          term.resize(target.cols, target.rows);\n          if (pocPinned) term.scrollToBottom();\n", "f3");
  },
  // F3 + 次の 2 フレームでも最下端に戻す (遅れて来る scroll event で ydisp がずれる場合)
  f3raf(src) {
    return replaceOnce(src, "          term.resize(target.cols, target.rows);\n",
      "          const pocBuf = term.buffer.active;\n          const pocPinned = pocBuf.viewportY === pocBuf.baseY;\n          term.resize(target.cols, target.rows);\n          if (pocPinned) { term.scrollToBottom(); requestAnimationFrame(() => { term.scrollToBottom(); requestAnimationFrame(() => term.scrollToBottom()); }); }\n", "f3raf");
  },
  // T3: 縦スワイプは常にスクロール (normal = scrollLines、alt = 矢印キー列 / DECCKM に従う)、
  // TUI に渡すのは tap だけ (スワイプと長押しの互換 mouse event を止める)、ページは動かさない。
  // xterm に対して使うのは公開 API (scrollLines / buffer / modes) と DOM event だけ。
  touch(src) {
    return replaceOnce(src, "  termEl.addEventListener('touchcancel', () => { terminalTouch = null; }, { passive: true });\n",
      "  termEl.addEventListener('touchcancel', () => { terminalTouch = null; }, { passive: true });\n" + `
  // 縦方向はブラウザに任せない (ページの scroll / bounce を起こさない)。横は #term の横 pan
  // (将来はカルーセル) に残し、pinch-zoom も残す。端で親へ連鎖させない。
  termEl.style.touchAction = 'pan-x pinch-zoom';
  termEl.style.overscrollBehavior = 'contain';
  const SWIPE_SLOP_PX = 10;
  const LONG_PRESS_MS = 500;
  let swipe = null;
  const swipeCellHeight = () => {
    const screen = term.element && term.element.querySelector('.xterm-screen');
    const h = screen ? screen.getBoundingClientRect().height : 0;
    return h > 0 ? h / term.rows : 0;
  };
  const swipeScroll = (n) => {
    if (term.buffer.active.type === 'normal') { term.scrollLines(n); return; }
    const seq = '\\x1b' + (term.modes.applicationCursorKeysMode ? 'O' : '[') + (n > 0 ? 'B' : 'A');
    sendBytesToWs(seq.repeat(Math.abs(n)));
  };
  termEl.addEventListener('touchstart', (event) => {
    swipe = null;
    if (textSelectionOpen || event.touches.length !== 1) return;
    const t = event.touches[0];
    swipe = { id: t.identifier, x0: t.clientX, y0: t.clientY, lastY: t.clientY, carry: 0, axis: null, t0: event.timeStamp };
  }, { capture: true, passive: true });
  termEl.addEventListener('touchmove', (event) => {
    if (!swipe) return;
    if (event.touches.length !== 1) { swipe = null; return; }
    const t = findTouch(event.touches, swipe.id);
    if (!t) return;
    // xterm 5.3 の touchmove (viewport.scrollTop を直接動かし、端では page へ bubble) を通さない。
    // 伝播を止めると既存の tap 判定にも移動量が届かないので、ここで渡す。
    updateTerminalTouchDistance(t);
    event.stopPropagation();
    if (!swipe.axis) {
      if (Math.hypot(t.clientX - swipe.x0, t.clientY - swipe.y0) < SWIPE_SLOP_PX) return;
      swipe.axis = Math.abs(t.clientY - swipe.y0) >= Math.abs(t.clientX - swipe.x0) ? 'y' : 'x';
    }
    if (swipe.axis !== 'y') return;
    if (event.cancelable) event.preventDefault();
    const h = swipeCellHeight();
    if (!h) return;
    // 指の移動量 1 セル高 = 1 行。端数は次の move に持ち越す (指に対して 1:1 で追従)
    swipe.carry += swipe.lastY - t.clientY;
    swipe.lastY = t.clientY;
    const n = Math.trunc(swipe.carry / h);
    if (!n) return;
    swipe.carry -= n * h;
    swipeScroll(n);
  }, { capture: true, passive: false });
  termEl.addEventListener('touchend', (event) => {
    const s = swipe;
    swipe = null;
    if (!s || !event.cancelable) return;
    // スワイプ / 長押しは互換 mouse event (= mouse report / link / click) を出させない
    if (s.axis || event.timeStamp - s.t0 > LONG_PRESS_MS) event.preventDefault();
  }, { capture: true, passive: false });
`, "touch");
  },
  // T3: touch の target を描き直されない要素に固定する。xterm 5.3 の DOM renderer は描画のたびに
  // 行の中の span を作り直すので、指を置いた span が DOM から外れ、以降の touchmove / touchend は
  // 外れた node に送られて祖先 (#term / document) に届かない。行の中身を hit test から外すと
  // target は作り直されない .xterm-screen になる。
  rowspe(src) {
    return replaceOnce(src, "  term.open(termEl);\n",
      "  term.open(termEl);\n  { const st = document.createElement('style'); st.textContent = '#term .xterm-rows { pointer-events: none; }'; document.head.appendChild(st); }\n", "rowspe");
  },
  // F4: 「利用者が最下端に居る」を利用者の操作 (wheel / key / pointer / touch) の後だけで記録し、
  // resize と再表示の後に描画が落ち着いてから (2 フレーム後) 最下端へ戻す。xterm の viewportY は
  // 利用者と無関係な scroll event (rows 増加直後の scrollTop のずれ、0 サイズでの scrollTop の
  // 0 への clamp) でも動くので、その値からは判定しない。
  f4(src) {
    src = replaceOnce(src, "  window.addEventListener('resize', scheduleFit);\n", `  let pocUserAtBottom = true;
  const pocNoteUserScroll = () => setTimeout(() => { const b = term.buffer.active; pocUserAtBottom = b.viewportY === b.baseY; }, 0);
  for (const type of ['wheel', 'keydown', 'pointerup', 'touchend']) termEl.addEventListener(type, pocNoteUserScroll, { capture: true, passive: true });
  const pocRestoreBottom = () => {
    if (!pocUserAtBottom) return;
    requestAnimationFrame(() => requestAnimationFrame(() => { if (pocUserAtBottom) term.scrollToBottom(); }));
  };
  term.onResize(pocRestoreBottom);
  if (typeof ResizeObserver !== 'undefined') new ResizeObserver(pocRestoreBottom).observe(termEl);
  document.addEventListener('visibilitychange', pocRestoreBottom);
  window.addEventListener('resize', scheduleFit);
`, "f4");
    return src;
  },
  // F5: 「最下端からの距離」を、枠が見えていて resize 直後でない時の scroll だけで記録し、
  // resize の 2 フレーム後と、枠が 0 から戻った時 / 再表示時にその距離へ戻す。
  // rows 増加直後の scrollTop のずれ (WebKit で常時、Chromium で時々) と、0 サイズでの scrollTop の
  // 0 への clamp は「resize 直後」「見えていない」に当たるので記録に入らない。
  f5(src) {
    src = replaceOnce(src, "  window.addEventListener('resize', scheduleFit);\n", `  const pocVisible = () => {
    if (document.visibilityState === 'hidden') return false;
    const cs = getComputedStyle(termEl);
    return termEl.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight) > 0
      && termEl.clientHeight - parseFloat(cs.paddingTop) - parseFloat(cs.paddingBottom) > 0;
  };
  let pocDistance = 0;
  let pocSettling = 0;
  // xterm 5.3 の onScroll は利用者の scroll (viewport 要素の scroll event 経由) では発火しない
  // (suppressScrollEvent) ので、viewport 要素の scroll event も見る。出力による移動は onScroll。
  // 枠の寸法が変わった時の scroll event は、ブラウザが viewport 要素の scrollTop を clamp したもの
  // (xterm はそれを読んで ydisp を動かす)。利用者の scroll ではないので記録せず、復元を予約する。
  // この scroll event は ResizeObserver より先に来るので、寸法の変化はここで見る。
  const pocViewportEl = term.element.querySelector('.xterm-viewport');
  let pocLastVH = pocViewportEl.clientHeight;
  const pocNote = () => {
    if (pocViewportEl.clientHeight !== pocLastVH) { pocLastVH = pocViewportEl.clientHeight; pocRestore(); return; }
    if (pocSettling || !pocVisible()) return;
    const b = term.buffer.active;
    pocDistance = b.baseY - b.viewportY;
    window.__pocFitLog?.push({ t: Math.round(performance.now()), note: pocDistance, vy: b.viewportY, base: b.baseY });
  };
  term.onScroll(pocNote);
  pocViewportEl.addEventListener('scroll', pocNote, { passive: true });
  const pocRestore = () => {
    pocSettling++;
    requestAnimationFrame(() => requestAnimationFrame(() => {
      pocSettling--;
      if (pocSettling || !pocVisible()) return;
      const b = term.buffer.active;
      const line = Math.max(0, b.baseY - pocDistance);
      window.__pocFitLog?.push({ t: Math.round(performance.now()), restore: line, vy: b.viewportY, base: b.baseY, dist: pocDistance });
      if (b.viewportY !== line) term.scrollToLine(line);
    }));
  };
  // rows 増加時のずれは term.resize の中で同期的に起き、onScroll もその中で発火する (onResize より前)。
  // resize の呼び出しそのものを「直後」に含めるため、呼び出しを包む (実装では grid を変える関数を 1 本にする)
  const pocResize = term.resize.bind(term);
  term.resize = (c, r) => { pocSettling++; try { pocResize(c, r); } finally { pocSettling--; } pocRestore(); };
  let pocWasVisible = pocVisible();
  if (typeof ResizeObserver !== 'undefined') new ResizeObserver(() => {
    const v = pocVisible();
    if (v && !pocWasVisible) pocRestore();
    pocWasVisible = v;
  }).observe(termEl);
  document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'visible') pocRestore(); });
  window.addEventListener('resize', scheduleFit);
`, "f5");
    return src;
  },
  // T3 (kawaz 裁定 2026-11-12): TUI へのマウス転送を常に止める。アプリの DECSET には触れない。
  // マウスに残すのは wheel のスクロール (normal = scrollback、alt = 矢印キー列) とドラッグ選択。
  // アプリがマウスを要求している間は、左 press を xterm 自身の強制選択の修飾キー付きで投げ直す
  // (Mac = Option + macOptionClickForcesSelection、他 = Shift)。mouseup は altKey を外す
  // (altClickMovesCursor の矢印キー列を出さないため)。T2 の縮小 (__pocScale) 中は座標も直す。
  mouselayer(src) {
    return replaceOnce(src, "  window.__hyouiTerm = term;\n", "  window.__hyouiTerm = term;\n" + `
  const pocMac = /Mac|iPhone|iPad|iPod/.test(navigator.platform);
  if (pocMac) term.options.macOptionClickForcesSelection = true;
  window.__pocScale = 1;
  const pocScreen = () => term.element.querySelector('.xterm-screen');
  const pocCoords = (ev) => {
    const s = window.__pocScale;
    if (s === 1) return { clientX: ev.clientX, clientY: ev.clientY };
    const r = pocScreen().getBoundingClientRect();
    return { clientX: r.left + (ev.clientX - r.left) / s, clientY: r.top + (ev.clientY - r.top) / s };
  };
  let pocDrag = false;
  const pocRedispatch = (ev, target, extra) => {
    const init = {
      bubbles: extra.bubbles ?? true, cancelable: true, composed: true, view: window,
      screenX: ev.screenX, screenY: ev.screenY, button: ev.button, buttons: ev.buttons, detail: ev.detail,
      altKey: ev.altKey, ctrlKey: ev.ctrlKey, metaKey: ev.metaKey, shiftKey: ev.shiftKey,
      ...pocCoords(ev), ...extra,
    };
    delete init.bubbles_;
    const ne = new MouseEvent(ev.type, init);
    ne.__poc = true;
    target.dispatchEvent(ne);
  };
  for (const type of ['mousedown', 'mousemove', 'mouseup', 'click', 'dblclick', 'auxclick', 'contextmenu']) {
    window.addEventListener(type, (ev) => {
      if (ev.__poc) return;
      const inside = !!term.element && term.element.contains(ev.target);
      if (!inside && !(pocDrag && (type === 'mousemove' || type === 'mouseup'))) return;
      const tracking = term.modes.mouseTrackingMode !== 'none';
      if (!tracking && window.__pocScale === 1) return; // 何も変えなくてよい時は素通し
      if (type === 'mousedown') pocDrag = ev.button === 0;
      if (type === 'mouseup') pocDrag = false;
      ev.stopImmediatePropagation();
      ev.preventDefault();
      const target = inside ? ev.target : document;
      if (!tracking) { pocRedispatch(ev, target, {}); return; }
      // ここから: アプリがマウスを要求している。xterm 5.3 は要求中、.xterm 要素の mouseup
      // (1000 以上) と mousemove (1003) を report にする。選択の延長と終了は document で受けるので、
      // 押している間の move と mouseup は document へ直接投げて .xterm を通さない。
      // 左ボタン以外は捨てる (report の元にしかならない)。
      if (ev.button !== 0 && type !== 'mousemove') return;
      if (type === 'mousedown') { pocRedispatch(ev, target, pocMac ? { altKey: true } : { shiftKey: true }); return; }
      if (type === 'mouseup') {
        // リンクの activate は .xterm-screen の mouseup で判定されるので、そこへは bubble させずに渡す
        if (inside) pocRedispatch(ev, pocScreen(), { altKey: false, bubbles: false });
        pocRedispatch(ev, document, { altKey: false });
        return;
      }
      if (type === 'mousemove') {
        // ボタンなしの move はリンク hover のためだけに、bubble させずに .xterm-screen へ渡す
        // (リンク検出は .xterm-screen、1003 の report は親の .xterm で受ける)
        if (pocDrag) pocRedispatch(ev, document, {});
        else if (inside) pocRedispatch(ev, pocScreen(), { bubbles: false });
        return;
      }
      // click / dblclick: リンクの activate は mouseup で済んでいる。.xterm には渡さない
      pocRedispatch(ev, pocScreen(), { bubbles: false });
    }, true);
  }
  let pocWheelCarry = 0;
  window.addEventListener('wheel', (ev) => {
    if (!term.element || !term.element.contains(ev.target)) return;
    if (term.modes.mouseTrackingMode === 'none') return; // xterm 本来の wheel (normal = scroll、alt = 矢印) のまま
    ev.stopImmediatePropagation();
    ev.preventDefault();
    const screen = pocScreen().getBoundingClientRect();
    const cellH = screen.height / term.rows;
    const lines = ev.deltaMode === 1 ? ev.deltaY : ev.deltaMode === 2 ? ev.deltaY * term.rows : ev.deltaY / cellH;
    pocWheelCarry += lines;
    const n = Math.trunc(pocWheelCarry);
    if (!n) return;
    pocWheelCarry -= n;
    if (term.buffer.active.type === 'normal') term.scrollLines(n);
    else sendBytesToWs(('\\x1b' + (term.modes.applicationCursorKeysMode ? 'O' : '[') + (n > 0 ? 'B' : 'A')).repeat(Math.abs(n)));
  }, { capture: true, passive: false });
`, "mouselayer");
  },
  // T2 (kawaz 裁定 2026-11-12): 非 leader を模して grid を ?poc_pty=<cols>x<rows> に固定し、
  // 描画済みの端末を transform: scale() で枠に収める (縮小のみ、余れば既定サイズで中央)。
  // embed の「.xterm 系を 100% に引き伸ばす」規則は外す。mouselayer と組で使う (座標補正)。
  scalefit(src) {
    return replaceOnce(src, "  window.__hyouiTerm = term;\n", "  window.__hyouiTerm = term;\n" + `
  {
    const pocPty = new URLSearchParams(location.search).get('poc_pty');
    if (pocPty) {
      const [pc, pr] = pocPty.split('x').map(Number);
      term.resize(pc, pr);
      for (const sheet of document.styleSheets) {
        let rules; try { rules = sheet.cssRules; } catch (_e) { continue; }
        for (let i = rules.length - 1; i >= 0; i--) {
          if (rules[i].selectorText && rules[i].selectorText.includes('#term .xterm-screen')) sheet.deleteRule(i);
        }
      }
      const st = document.createElement('style');
      st.textContent = '#term { display: flex; align-items: center; justify-content: center; overflow: hidden !important; background: repeating-linear-gradient(45deg, #2a2a2a 0 6px, #333 6px 12px) !important; } #term .xterm { flex: none; transform-origin: center center; background: ' + background + '; }';
      document.head.appendChild(st);
      const fit = () => {
        const cs = getComputedStyle(termEl);
        const W = termEl.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight);
        const H = termEl.clientHeight - parseFloat(cs.paddingTop) - parseFloat(cs.paddingBottom);
        const el = term.element;
        if (!(W > 0 && H > 0) || !el.offsetWidth) return;
        const s = Math.min(1, W / el.offsetWidth, H / el.offsetHeight);
        el.style.transform = s === 1 ? '' : 'scale(' + s + ')';
        window.__pocScale = s;
      };
      new ResizeObserver(fit).observe(termEl);
      term.onResize(() => requestAnimationFrame(fit));
      window.__pocFitNow = fit;
    }
  }
`, "scalefit");
  },
};

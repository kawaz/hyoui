// T2: 与えられた cols x rows の grid を、外枠 W x H に「崩さず縮小 / 余れば中央に元サイズ」で置く。
// 方式: 'font' = 収まる fontSize を探して設定 / 'zoom' = CSS zoom / 'scale' = transform: scale()
//       'scale-fixed' = scale + capture phase でマウス座標を逆変換して投げ直す
// xterm に対して使うのは公開 API (options.fontSize / write / onData / getSelection / buffer) と DOM だけ。
(() => {
  const DEFAULT_FS = 13;
  const FONT = '"HackGen Console NF", Menlo, "DejaVu Sans Mono", Consolas, "Courier New", monospace';
  const outer = document.getElementById('outer');
  const frame = document.getElementById('frame');
  const termEl = document.getElementById('term');
  let term = null;
  let scale = 1;
  const data = [];
  const nextFrame = () => new Promise((r) => requestAnimationFrame(() => r()));
  const write = (s) => new Promise((r) => term.write(s, r));
  const screenEl = () => term.element.querySelector('.xterm-screen');

  // 検査用の画面: 外周の罫線、半ブロック、全角、絵文字、Nerd Font、URL を既知のセルに置く
  function pattern(cols, rows) {
    const at = (r, c, s) => `\x1b[${r + 1};${c + 1}H${s}`;
    let s = '\x1b[2J';
    s += at(0, 0, '┌' + '─'.repeat(cols - 2) + '┐');
    for (let r = 1; r < rows - 1; r++) s += at(r, 0, '│') + at(r, cols - 1, '│');
    s += at(rows - 1, 0, '└' + '─'.repeat(cols - 2) + '┘');
    const body = [
      '▀▄█▌▐░▒▓ ▀▄▀▄▀▄▀▄',
      'あいう日本語テキスト全角',
      '😀🎉👍 emoji',
      ' nerd',
      'https://example.com/hyoui-link',
      'abcdefghijklmnopqrstuvwxyz0123456789',
    ];
    body.forEach((t, i) => { if (i + 1 < rows - 1) s += at(i + 1, 2, t); });
    s += at(Math.min(rows - 2, 8), Math.min(cols - 3, 20), '');
    return s;
  }

  async function setup({ cols, rows, W, H, method }) {
    // ?rowspe=1: T3 の修正候補 (.xterm-rows を hit test から外す) を当てた状態で同じ検査をする
    if (new URLSearchParams(location.search).get('rowspe') === '1') {
      const st = document.createElement('style');
      st.textContent = '#term .xterm-rows { pointer-events: none; }';
      document.head.appendChild(st);
    }
    outer.style.width = `${W}px`;
    outer.style.height = `${H}px`;
    await document.fonts.load(`${DEFAULT_FS}px ${FONT}`);
    term = new Terminal({ cols, rows, fontSize: DEFAULT_FS, fontFamily: FONT, lineHeight: 1, scrollback: 100,
      allowProposedApi: true, theme: { background: '#111', foreground: '#e0e0e0' } });
    term.loadAddon(new window.Unicode11Addon.Unicode11Addon());
    term.unicode.activeVersion = '11';
    window.__pocLinkHits = 0;
    term.loadAddon(new window.WebLinksAddon.WebLinksAddon(() => { window.__pocLinkHits++; }));
    term.open(termEl);
    // session.js と同じ IME textarea の再同期 (xterm 5.3 はカーソル移動時にしか textarea を動かさない)
    term.onRender(() => { try { term._core._syncTextArea(); } catch (_e) {} });
    term.onData((d) => data.push(d));
    term.onBinary((d) => data.push(d));
    await write(pattern(cols, rows));
    await nextFrame();
    const base = screenEl().getBoundingClientRect();
    const s = Math.min(1, W / base.width, H / base.height);
    const info = { method, base: `${base.width.toFixed(1)}x${base.height.toFixed(1)}`, wantScale: s };
    if (method === 'font' || method === 'font-int') Object.assign(info, await fitFont(W, H, method === 'font-int'));
    else if (method === 'zoom') { frame.style.zoom = String(s); scale = s; }
    else if (method.startsWith('scale')) {
      frame.style.transform = `scale(${s})`;
      frame.style.transformOrigin = 'center center';
      scale = s;
      if (method === 'scale-fixed') installMouseFix();
    }
    await nextFrame(); await nextFrame();
    window.__pocTerm = term;
    return info;
  }

  // 方式 (a): 既定 fontSize で収まればそのまま。収まらなければ比で当たりを付け、
  // 実寸 (.xterm-screen の DOM 寸法) で収まるまで 2% ずつ下げる。
  async function fitFont(W, H, integer) {
    let fs = DEFAULT_FS;
    let r = screenEl().getBoundingClientRect();
    let iterations = 0;
    if (r.width <= W && r.height <= H) return { fontSize: fs, iterations };
    fs = Math.floor(DEFAULT_FS * Math.min(W / r.width, H / r.height) * 100) / 100;
    if (integer) fs = Math.max(1, Math.floor(fs));
    for (; iterations < 40; iterations++) {
      term.options.fontSize = fs;
      r = screenEl().getBoundingClientRect();
      if (r.width <= W && r.height <= H) break;
      fs = integer ? fs - 1 : Math.floor(fs * 98) / 100;
    }
    return { fontSize: fs, iterations, syncScreen: `${r.width.toFixed(1)}x${r.height.toFixed(1)}` };
  }

  // 方式 (c) の補正: 縮めた要素の中心を原点にマウス座標を逆変換し、合成イベントで投げ直す
  function installMouseFix() {
    let dragging = false;
    for (const type of ['mousedown', 'mousemove', 'mouseup', 'click', 'dblclick', 'auxclick', 'contextmenu', 'wheel']) {
      window.addEventListener(type, (ev) => {
        if (ev.__pocFixed) return;
        const inside = frame.contains(ev.target);
        if (!inside && !dragging) return;
        if (type === 'mousedown') dragging = true;
        if (type === 'mouseup') setTimeout(() => { dragging = false; }, 0);
        ev.stopImmediatePropagation();
        ev.preventDefault();
        // xterm は (clientX - 画面要素の見た目の左端) / 縮める前のセル幅 で桁を出すので、
        // 見た目の左上を原点に 1/scale 倍した座標を渡す
        const r = screenEl().getBoundingClientRect();
        const ox = r.left;
        const oy = r.top;
        const init = {
          bubbles: true, cancelable: true, composed: true, view: window,
          clientX: ox + (ev.clientX - ox) / scale, clientY: oy + (ev.clientY - oy) / scale,
          screenX: ev.screenX, screenY: ev.screenY, button: ev.button, buttons: ev.buttons, detail: ev.detail,
          altKey: ev.altKey, ctrlKey: ev.ctrlKey, metaKey: ev.metaKey, shiftKey: ev.shiftKey,
        };
        const ne = type === 'wheel'
          ? new WheelEvent(type, { ...init, deltaX: ev.deltaX, deltaY: ev.deltaY, deltaMode: ev.deltaMode })
          : new MouseEvent(type, init);
        ne.__pocFixed = true;
        (inside ? ev.target : document).dispatchEvent(ne);
      }, true);
    }
  }

  // 描画の崩れ: 各セルの glyph の左端が「見た目のセル格子」から何セルずれているか
  function glyphCheck() {
    const scr = screenEl().getBoundingClientRect();
    const vcw = scr.width / term.cols;
    const vch = scr.height / term.rows;
    const rowEls = term.element.querySelectorAll('.xterm-rows > div');
    const buf = term.buffer.active;
    let maxDev = 0; let worst = null; let maxRight = 0; let checked = 0; let rowOverflow = 0;
    for (let r = 0; r < term.rows; r++) {
      const rowEl = rowEls[r];
      const line = buf.getLine(buf.viewportY + r);
      if (!rowEl || !line) continue;
      if (rowEl.scrollWidth > rowEl.clientWidth + 1) rowOverflow++;
      const nodes = [];
      const walker = document.createTreeWalker(rowEl, NodeFilter.SHOW_TEXT);
      while (walker.nextNode()) nodes.push(walker.currentNode);
      let ni = 0; let off = 0;
      const take = (n) => {
        while (ni < nodes.length && off >= nodes[ni].length) { ni++; off = 0; }
        if (ni >= nodes.length) return null;
        const range = document.createRange();
        range.setStart(nodes[ni], off);
        let rem = n;
        while (rem > 0 && ni < nodes.length) {
          const avail = nodes[ni].length - off;
          if (avail >= rem) { off += rem; rem = 0; } else { rem -= avail; ni++; off = 0; }
        }
        range.setEnd(nodes[Math.min(ni, nodes.length - 1)], ni < nodes.length ? off : nodes[nodes.length - 1].length);
        return range;
      };
      const len = line.translateToString(true).length ? line.length : 0;
      let last = -1;
      for (let c = 0; c < len; c++) { const cell = line.getCell(c); if (cell && cell.getChars() && cell.getChars() !== ' ') last = c; }
      for (let c = 0; c <= last; c++) {
        const cell = line.getCell(c);
        if (!cell || cell.getWidth() === 0) continue;
        const ch = cell.getChars() || ' ';
        const range = take(ch.length);
        if (!range || ch === ' ') continue;
        const gr = range.getBoundingClientRect();
        if (gr.width === 0) continue;
        checked++;
        const dev = Math.abs((gr.left - scr.left) / vcw - c);
        maxRight = Math.max(maxRight, (gr.right - scr.left) / vcw);
        if (dev > maxDev) { maxDev = dev; worst = { r, c, ch, left: +((gr.left - scr.left) / vcw).toFixed(2) }; }
      }
    }
    return { checked, maxDevCells: +maxDev.toFixed(3), worst, maxRightCells: +maxRight.toFixed(2), rowOverflow, vcw: +vcw.toFixed(3), vch: +vch.toFixed(3) };
  }

  function inspect() {
    const scr = screenEl().getBoundingClientRect();
    const out = outer.getBoundingClientRect();
    const ta = term.textarea.getBoundingClientRect();
    const buf = term.buffer.active;
    const vcw = scr.width / term.cols;
    const vch = scr.height / term.rows;
    return {
      fontSize: term.options.fontSize,
      screen: `${scr.width.toFixed(1)}x${scr.height.toFixed(1)}`,
      outer: `${out.width}x${out.height}`,
      fits: scr.width <= out.width + 0.5 && scr.height <= out.height + 0.5,
      centered: `${(scr.left - out.left).toFixed(1)},${(out.right - scr.right).toFixed(1)} / ${(scr.top - out.top).toFixed(1)},${(out.bottom - scr.bottom).toFixed(1)}`,
      rowEls: term.element.querySelectorAll('.xterm-rows > div').length,
      glyph: glyphCheck(),
      // IME textarea はカーソルのセルに居るべき (見た目の座標で比べる)
      textareaCell: { col: +((ta.left - scr.left) / vcw).toFixed(2), row: +((ta.top - scr.top) / vch).toFixed(2), cursor: `${buf.cursorX},${buf.cursorY}` },
    };
  }

  function cellCenter(c, r) {
    const scr = screenEl().getBoundingClientRect();
    return { x: scr.left + (c + 0.5) * scr.width / term.cols, y: scr.top + (r + 0.5) * scr.height / term.rows };
  }

  window.poc = {
    setup, inspect, cellCenter,
    write: (s) => write(s),
    takeData: () => data.splice(0),
    selection: () => term.getSelection(),
    clearSelection: () => term.clearSelection(),
    focus: () => term.focus(),
    pointerClass: () => term.element.classList.contains('xterm-cursor-pointer') || !!term.element.querySelector('.xterm-cursor-pointer'),
    measureFont: async (fs) => { term.options.fontSize = fs; await nextFrame(); const r = screenEl().getBoundingClientRect(); return { fs, cellW: r.width / term.cols, cellH: r.height / term.rows }; },
  };
})();

// T2 / T3 (findings の節。kawaz 裁定 2026-11-12 = DR-0039 決定 6 / 7 の実装後): 実 session.js + mouselayer (+ scalefit) で、
// 「転送は常に止まる」「wheel / スワイプでスクロール」「ドラッグ選択とコピー」「リンクの click」
// 「縮小しても描画が 1 セルも変わらない・行溢れが無い」を確かめる。
// usage: node t4.mjs [engine,...] [config,...]
//   config: base (現行 session.js、対照) / leader (mouselayer、縮小なし) / scaled (160x50 を 900x600 に縮小) / tiny (200x60 を 390x600 に縮小)
import { launch, devices, BASE, OUT, sleep, spawn, emit, log, clear, kill } from './lib.mjs';
import { writeFileSync } from 'node:fs';

const engines = (process.argv[2] ?? 'chromium,webkit').split(',');
const configs = (process.argv[3] ?? 'base,leader,scaled,tiny').split(',');
const FIX = 'expose,mouselayer,touch,rowspe';
const CONFIG = {
  base: { variant: 'expose', q: 'embed=1&resize=1', vp: { width: 900, height: 600 }, leader: true },
  leader: { variant: FIX, q: 'embed=1&resize=1', vp: { width: 900, height: 600 }, leader: true },
  scaled: { variant: `${FIX},scalefit`, q: 'embed=1&poc_pty=160x50', vp: { width: 900, height: 600 }, leader: false, pty: [160, 50] },
  tiny: { variant: `${FIX},scalefit`, q: 'embed=1&poc_pty=200x60', vp: { width: 390, height: 600 }, leader: false, pty: [200, 60] },
  // 実装後の session.js (variant なし)。非 leader の grid は resize.info で PTY に合わせる
  'impl-leader': { variant: 'none', q: 'embed=1', vp: { width: 900, height: 600 }, leader: true },
  'impl-scaled': { variant: 'none', q: 'embed=1', vp: { width: 900, height: 600 }, leader: false, pty: [160, 50] },
  'impl-tiny': { variant: 'none', q: 'embed=1', vp: { width: 390, height: 600 }, leader: false, pty: [200, 60] },
};
const MOUSE = { none: '', '1000': '\x1b[?1000h\x1b[?1006h', '1002': '\x1b[?1002h\x1b[?1006h', '1003': '\x1b[?1003h\x1b[?1006h' };
const block = [
  'SELECT-ME abcdefghijklmnopqrstuvwxyz 0123456789',
  'LINK1 \x1b]8;;https://example.com/osc8\x1b\\osc8-link-text\x1b]8;;\x1b\\ tail',
  'LINK2 https://example.com/plain-url tail',
  '┌──────┐ ▀▄█ あいう 😀 ',
].join('\r\n');
const hist = Array.from({ length: 300 }, (_, i) => `hist ${i + 1} ─ あいう ` + 'x'.repeat((i * 7) % 40)).join('\r\n');
const BUFS = { normal: hist + '\r\n' + block + '\r\n', alt: hist + '\x1b[?1049h\x1b[H\x1b[2J' + block + '\r\n' };
const reportsIn = (input) => {
  const s = input.map((x) => Buffer.from(x.hex, 'hex').toString('latin1')).join('');
  return { mouse: (s.match(/\x1b\[<\d+;\d+;\d+[Mm]|\x1b\[M[\s\S]{3}/g) || []).length, arrows: (s.match(/\x1b[\[O][AB]/g) || []).length, other: s.replace(/\x1b\[<\d+;\d+;\d+[Mm]|\x1b\[M[\s\S]{3}|\x1b[\[O][AB]/g, '').length };
};

// 画面内で文字列のあるセル (col,row) を探し、そのセル中央の見た目の座標を返す
async function cellOf(page, needle, offset = 0) {
  return page.evaluate(([needle, offset]) => {
    const t = window.__hyouiTerm; const b = t.buffer.active;
    // セル幅は描画の実値 (観測用に内部の dimensions を読む。embed は .xterm-screen を 100% に引き伸ばすので DOM の幅では割れない)
    const scr = t.element.querySelector('.xterm-screen').getBoundingClientRect();
    const s = window.__hyouiLayout?.scale ?? window.__pocScale ?? 1;
    const dims = t._core._renderService.dimensions.css.cell;
    const cw = dims.width * s; const chh = dims.height * s;
    for (let r = 0; r < t.rows; r++) {
      const line = b.getLine(b.viewportY + r); if (!line) continue;
      // セル単位で文字列を作り、検索結果をセル番号に直す
      let text = ''; const cellAt = [];
      for (let c = 0; c < t.cols; c++) { const cell = line.getCell(c); if (!cell || cell.getWidth() === 0) continue; const ch = cell.getChars() || ' '; for (let k = 0; k < ch.length; k++) cellAt.push(c); text += ch; }
      const i = text.indexOf(needle); if (i < 0) continue;
      const c = cellAt[i + offset];
      return { c, r, x: scr.left + (c + 0.5) * cw, y: scr.top + (r + 0.5) * chh, line: line.translateToString(true) };
    }
    return null;
  }, [needle, offset]);
}

// 縮小しても glyph の並びが変わらないか: 縮小を外した時の glyph の位置と、縮小中の位置を縮小率で割り戻したものの差 (セル)
async function renderCheck(page) {
  return page.evaluate(() => {
    const t = window.__hyouiTerm; const el = t.element; const termEl = document.getElementById('term');
    const screen = el.querySelector('.xterm-screen');
    const s = window.__hyouiLayout?.scale ?? window.__pocScale ?? 1;
    const positions = () => {
      const scr = screen.getBoundingClientRect(); const out = [];
      for (const row of el.querySelectorAll('.xterm-rows > div')) {
        const w = document.createTreeWalker(row, NodeFilter.SHOW_TEXT); let n;
        while ((n = w.nextNode())) for (let i = 0; i < n.length; i += 7) { const rg = document.createRange(); rg.setStart(n, i); rg.setEnd(n, i + 1); const r = rg.getBoundingClientRect(); if (r.width) out.push([r.left - scr.left, r.top - scr.top]); }
      }
      return { scr, out };
    };
    const scaled = positions();
    const tr = el.style.transform; el.style.transform = '';
    const plain = positions();
    el.style.transform = tr;
    const cellW = plain.scr.width / t.cols; const cellH = plain.scr.height / t.rows;
    let maxDx = 0; let maxDy = 0;
    plain.out.forEach(([x, y], i) => { const [sx, sy] = scaled.out[i] ?? [NaN, NaN]; maxDx = Math.max(maxDx, Math.abs(sx / s - x) / cellW); maxDy = Math.max(maxDy, Math.abs(sy / s - y) / cellH); });
    const tb = termEl.getBoundingClientRect(); const cs = getComputedStyle(termEl);
    const box = { l: tb.left + parseFloat(cs.borderLeftWidth) + parseFloat(cs.paddingLeft), r: tb.right - parseFloat(cs.borderRightWidth) - parseFloat(cs.paddingRight), t: tb.top + parseFloat(cs.borderTopWidth) + parseFloat(cs.paddingTop), b: tb.bottom - parseFloat(cs.borderBottomWidth) - parseFloat(cs.paddingBottom) };
    const v = scaled.scr;
    let overflowRows = 0;
    for (const row of el.querySelectorAll('.xterm-rows > div')) if (row.scrollWidth > screen.offsetWidth + 1) overflowRows++;
    return {
      scale: +s.toFixed(4), grid: `${t.cols}x${t.rows}`,
      layout: `${screen.offsetWidth}x${screen.offsetHeight}`, visual: `${v.width.toFixed(1)}x${v.height.toFixed(1)}`,
      aspectDiff: +Math.abs(v.width / v.height - screen.offsetWidth / screen.offsetHeight).toFixed(4),
      inside: v.left >= box.l - 0.5 && v.right <= box.r + 0.5 && v.top >= box.t - 0.5 && v.bottom <= box.b + 0.5,
      margins: `${(v.left - box.l).toFixed(1)},${(box.r - v.right).toFixed(1)}/${(v.top - box.t).toFixed(1)},${(box.b - v.bottom).toFixed(1)}`,
      glyphs: plain.out.length, glyphShiftCells: `${maxDx.toFixed(3)}x${maxDy.toFixed(3)}`,
      rowEls: el.querySelectorAll('.xterm-rows > div').length, overflowRows,
    };
  });
}

const results = [];
for (const engine of engines) {
  const browser = await launch(engine);
  for (const cname of configs) {
    const cfg = CONFIG[cname];
    for (const [mname, mseq] of Object.entries(MOUSE)) {
      for (const [bname, bseq] of Object.entries(BUFS)) {
        const id = `t4-${engine}-${cname}-${mname}-${bname}`;
        await spawn(id, ['sh', '-c', 'stty raw -echo; exec cat >/dev/null'], cfg.pty?.[0] ?? 80, cfg.pty?.[1] ?? 24, cfg.leader);
        const ctx = await browser.newContext({ viewport: cfg.vp });
        const page = await ctx.newPage();
        let popups = 0;
        ctx.on('page', () => { popups++; });
        await page.goto(`${BASE}/sessions/${id}?${cfg.q}&${cfg.variant === 'none' ? '' : 'poc_variant=' + cfg.variant}`);
        await page.waitForFunction(() => /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { polling: 100, timeout: 15000 });
        await sleep(900);
        await emit(id, bseq + mseq);
        await sleep(500);
        await page.evaluate(() => window.__pocFitNow?.());
        await sleep(200);
        const r = { engine, config: cname, mouse: mname, buf: bname };
        if (cfg.pty) r.render = await renderCheck(page);
        // ドラッグ選択: 'c' から 'l' の手前まで
        await clear(id);
        const a = await cellOf(page, 'SELECT-ME abc', 12);
        const z = await cellOf(page, 'SELECT-ME abcdefghijklm', 21);
        await page.mouse.move(a.x, a.y); await page.mouse.down();
        for (let i = 1; i <= 6; i++) await page.mouse.move(a.x + (z.x - a.x) * i / 6, a.y);
        await page.mouse.up();
        await sleep(100);
        r.sel = await page.evaluate(() => window.__hyouiTerm.getSelection());
        r.selExpected = a.line.slice(a.line.indexOf('SELECT-ME') + 12, a.line.indexOf('SELECT-ME') + 21);
        // コピー (選択を保ったまま、端末に focus して Cmd/Ctrl+C)
        await page.evaluate(() => { window.__pocCopied = null; document.addEventListener('copy', (e) => { setTimeout(() => {}, 0); window.__pocCopied = e.clipboardData?.getData('text/plain') ?? null; }, { once: true }); });
        await page.keyboard.press(process.platform === 'darwin' ? 'Meta+c' : 'Control+c');
        await sleep(100);
        r.copied = await page.evaluate(() => window.__pocCopied);
        r.dragBytes = reportsIn((await log(id)).input);
        // click / hover / wheel
        await clear(id);
        await page.mouse.click(a.x, a.y);
        await page.mouse.move(a.x + 40, a.y + 20, { steps: 4 });
        r.clickHoverBytes = reportsIn((await log(id)).input);
        await clear(id);
        const vy0 = await page.evaluate(() => window.__hyouiTerm.buffer.active.viewportY);
        await page.mouse.move(a.x, a.y);
        await page.mouse.wheel(0, -300);
        await sleep(300);
        r.wheel = { vy: (await page.evaluate(() => window.__hyouiTerm.buffer.active.viewportY)) - vy0, ...reportsIn((await log(id)).input) };
        await page.evaluate(() => window.__hyouiTerm.scrollToBottom());
        await sleep(100);
        // リンクの click (OSC 8 / 素の URL)
        for (const [k, needle, off] of [['osc8', 'osc8-link-text', 3], ['plain', 'https://example.com/plain-url', 10]]) {
          await clear(id);
          const p = await cellOf(page, needle, off);
          const before = popups;
          await page.mouse.move(p.x - 30, p.y - 30); await page.mouse.move(p.x, p.y, { steps: 3 }); await sleep(120);
          await page.mouse.click(p.x, p.y);
          await sleep(400);
          r[k] = { opened: popups - before, ...reportsIn((await log(id)).input) };
        }
        await page.screenshot({ path: `${OUT}/t4-${engine}-${cname}-${mname}-${bname}.png` });
        results.push(r);
        const f = (o) => `mouse${o.mouse}/arrow${o.arrows}/other${o.other}`;
        console.log([engine, cname, mname, bname,
          r.render ? `scale=${r.render.scale} visual=${r.render.visual} inside=${r.render.inside} margins=${r.render.margins} aspectDiff=${r.render.aspectDiff} glyphShift=${r.render.glyphShiftCells} overflowRows=${r.render.overflowRows}` : '-',
          `sel=${r.sel === r.selExpected ? 'ok' : JSON.stringify(r.sel) + '!=' + JSON.stringify(r.selExpected)}`, `copy=${r.copied === r.selExpected ? 'ok' : JSON.stringify(r.copied)}`,
          `drag:${f(r.dragBytes)}`, `click+hover:${f(r.clickHoverBytes)}`, `wheel:vy${r.wheel.vy} ${f(r.wheel)}`,
          `osc8:open${r.osc8.opened} ${f(r.osc8)}`, `plain:open${r.plain.opened} ${f(r.plain)}`].join(' | '));
        await ctx.close();
        await kill(id);
      }
    }
  }
  await browser.close();
}
writeFileSync(`${OUT}/t4.json`, JSON.stringify(results, null, 1));

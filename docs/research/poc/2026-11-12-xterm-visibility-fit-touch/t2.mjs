// T2: content-fit の方式比較 (font / zoom / scale / scale-fixed) を Chromium と WebKit で計測する。
// usage: node t2.mjs [engine,...] [method,...]
import { launch, BASE, OUT, sleep } from './lib.mjs';
import { writeFileSync } from 'node:fs';

const engines = (process.argv[2] ?? 'chromium,webkit').split(',');
const methods = (process.argv[3] ?? 'font,zoom,scale,scale-fixed').split(',');
const query = process.argv[4] ?? '';
const CASES = [[80, 24, 1200, 800], [120, 40, 600, 400], [100, 30, 700, 300], [200, 60, 390, 600]];
const results = [];

const SGR = /\x1b\[<(\d+);(\d+);(\d+)([Mm])/g;
function presses(chunks) {
  const out = [];
  for (const m of chunks.join('').matchAll(SGR)) if (m[4] === 'M' && m[1] === '0') out.push(`${+m[2] - 1},${+m[3] - 1}`);
  return out;
}

for (const engine of engines) {
  const browser = await launch(engine);
  // 最小 font-size の制限に当たるか (font 方式の前提)
  {
    const page = await browser.newPage({ viewport: { width: 1400, height: 900 } });
    await page.goto(`${BASE}/poc/fit.html`);
    await page.evaluate(() => window.poc.setup({ cols: 80, rows: 24, W: 1300, H: 800, method: 'font' }));
    const rows = [];
    for (const fs of [13, 8, 6, 5, 4, 3.5, 3, 2.5, 2, 1.5, 1]) rows.push(await page.evaluate((f) => window.poc.measureFont(f), fs));
    console.log(engine, 'fontSize -> cell', rows.map((r) => `${r.fs}:${r.cellW.toFixed(3)}x${r.cellH.toFixed(2)}`).join(' '));
    await page.close();
  }
  for (const [cols, rows, W, H] of CASES) {
    for (const method of methods) {
      const page = await browser.newPage({ viewport: { width: 1400, height: 900 } });
      page.on('pageerror', (e) => console.log('pageerror', e.message));
      await page.goto(`${BASE}/poc/fit.html${query}`);
      const info = await page.evaluate((a) => window.poc.setup(a), { cols, rows, W, H, method });
      const ins = await page.evaluate(() => window.poc.inspect());
      // マウス座標: SGR 1006 の press の桁・行が、見た目でクリックしたセルと一致するか
      await page.evaluate(() => window.poc.write('\x1b[?1000h\x1b[?1006h'));
      await page.evaluate(() => window.poc.takeData());
      const targets = [[0, 0], [cols - 1, 0], [0, rows - 1], [cols - 1, rows - 1], [Math.floor(cols / 2), Math.floor(rows / 2)]];
      const mouse = [];
      for (const [c, r] of targets) {
        const p = await page.evaluate(([c, r]) => window.poc.cellCenter(c, r), [c, r]);
        await page.mouse.click(p.x, p.y);
        await sleep(30);
        const got = presses(await page.evaluate(() => window.poc.takeData()));
        mouse.push(got[0] === `${c},${r}` ? 'ok' : `${c},${r}->${got[0] ?? 'none'}`);
      }
      await page.evaluate(() => window.poc.write('\x1b[?1000l\x1b[?1006l'));
      // ドラッグ選択: 英数字の行 (row 6) の 4..13 桁
      let sel = null;
      if (rows > 8) {
        const a = await page.evaluate(() => window.poc.cellCenter(4, 6));
        const b = await page.evaluate(() => window.poc.cellCenter(13, 6));
        await page.mouse.move(a.x, a.y); await page.mouse.down();
        for (let i = 1; i <= 6; i++) await page.mouse.move(a.x + (b.x - a.x) * i / 6, a.y);
        await page.mouse.up();
        sel = await page.evaluate(() => window.poc.selection());
        await page.evaluate(() => window.poc.clearSelection());
      }
      // リンク hover: URL (row 5, col 2..) の中ほど
      let link = null;
      if (rows > 7) {
        const p = await page.evaluate(() => window.poc.cellCenter(12, 5));
        await page.mouse.move(p.x - 40, p.y - 40);
        await page.mouse.move(p.x, p.y, { steps: 3 });
        await sleep(150);
        const hover = await page.evaluate(() => window.poc.pointerClass());
        const off = await page.evaluate(() => window.poc.cellCenter(12, 7));
        await page.mouse.move(off.x, off.y, { steps: 3 });
        await sleep(150);
        const away = await page.evaluate(() => window.poc.pointerClass());
        link = `hover=${hover} away=${away}`;
      }
      // click で端末に focus が入るか (scale-fixed は合成 event なので既定動作が起きない懸念)
      await page.evaluate(() => document.activeElement && document.activeElement.blur());
      { const p = await page.evaluate(() => window.poc.cellCenter(30, 2)); await page.mouse.click(p.x, p.y); }
      const focused = await page.evaluate(() => document.activeElement === window.__pocTerm.textarea);
      await page.evaluate(() => window.poc.focus());
      const ta = (await page.evaluate(() => window.poc.inspect())).textareaCell;
      const shot = `${OUT}/t2-${engine}-${cols}x${rows}-${W}x${H}-${method}.png`;
      await page.screenshot({ path: shot, clip: { x: 0, y: 0, width: W, height: H } });
      const r = { engine, case: `${cols}x${rows}->${W}x${H}`, method, info, ins, mouse, sel, link, focused, textarea: ta, shot };
      results.push(r);
      console.log([engine, r.case, method, `fs=${ins.fontSize}${info.iterations !== undefined ? '(' + info.iterations + 'it)' : ''}`, `scale=${info.wantScale.toFixed(3)}`, `screen=${ins.screen}`, `fits=${ins.fits}`, `margins=${ins.centered}`,
        `glyphDev=${ins.glyph.maxDevCells}${ins.glyph.worst ? '@' + JSON.stringify(ins.glyph.worst) : ''}`, `right=${ins.glyph.maxRightCells}/${cols}`, `rowOverflow=${ins.glyph.rowOverflow}`, `checked=${ins.glyph.checked}`,
        `mouse=[${mouse}]`, `sel=${JSON.stringify(sel)}`, `link=${link}`, `clickFocus=${focused}`, `ta=${ta.col},${ta.row} cur=${ta.cursor}`].join(' | '));
      await page.close();
    }
  }
  await browser.close();
}
writeFileSync(`${OUT}/t2${query ? '-' + query.replace(/[^a-z0-9]/gi, '') : ''}.json`, JSON.stringify(results, null, 1));

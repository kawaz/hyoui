// 実装後: マウス追跡中もキー入力が遮断されないこと / tap でリンクが開き mouse report が出ないこと (等倍と縮小時)。
import { launch, devices, BASE, sleep, spawn, emit, log, clear, kill } from './lib.mjs';
const engines = (process.argv[2] ?? 'chromium,webkit').split(',');
const block = 'LINK2 https://example.com/plain-url tail\r\nLINK1 \x1b]8;;https://example.com/osc8\x1b\\osc8-link-text\x1b]8;;\x1b\\ tail\r\n';
for (const engine of engines) {
  const browser = await launch(engine);
  for (const [name, leader, pty] of [['leader', true, [80, 24]], ['scaled', false, [200, 60]]]) {
    for (const mouse of ['none', '1003']) {
      const id = `t7-${engine}-${name}-${mouse}`;
      await spawn(id, ['sh', '-c', 'stty raw -echo; exec cat >/dev/null'], pty[0], pty[1], leader);
      const ctx = await browser.newContext({ ...(engine === 'webkit' ? devices['iPhone 15'] : devices['Pixel 7']) });
      let popups = 0; ctx.on('page', () => { popups++; });
      const page = await ctx.newPage();
      await page.goto(`${BASE}/sessions/${id}?embed=1`);
      await page.waitForFunction(() => /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { polling: 100, timeout: 15000 });
      await sleep(800);
      await emit(id, '\x1b[H\x1b[2J' + block + (mouse === '1003' ? '\x1b[?1003h\x1b[?1006h' : ''));
      await sleep(400);
      const cell = (needle, off) => page.evaluate(([needle, off]) => {
        const t = window.__hyouiTerm; const b = t.buffer.active; const s = window.__hyouiLayout.scale;
        const scr = t.element.querySelector('.xterm-screen').getBoundingClientRect(); const d = t._core._renderService.dimensions.css.cell;
        for (let r = 0; r < t.rows; r++) { const l = b.getLine(b.viewportY + r)?.translateToString(true) ?? ''; const i = l.indexOf(needle); if (i >= 0) return { x: scr.left + (i + off + 0.5) * d.width * s, y: scr.top + (r + 0.5) * d.height * s }; }
        return null;
      }, [needle, off]);
      const out = [];
      for (const [k, needle, off] of [['tap-plain', 'https://example.com/plain-url', 10], ['tap-osc8', 'osc8-link-text', 3], ['tap-text', 'tail', 1]]) {
        await clear(id);
        const p = await cell(needle, off);
        const before = popups;
        // 1 回目の tap は focus を入れるだけになりうるので、focus 済みの状態で tap する
        await page.evaluate(() => window.__hyouiTerm.focus());
        await page.touchscreen.tap(p.x, p.y);
        await sleep(500);
        const input = (await log(id)).input.map((x) => Buffer.from(x.hex, 'hex').toString('latin1')).join('');
        out.push(`${k}: open${popups - before} mouseReports=${(input.match(/\x1b\[<\d+;\d+;\d+[Mm]/g) || []).length}`);
      }
      await clear(id);
      await page.evaluate(() => window.__hyouiTerm.focus());
      await page.keyboard.type('xy');
      await page.keyboard.press('Enter');
      await sleep(300);
      const keys = (await log(id)).input.map((x) => x.text).join('');
      out.push(`keys=${JSON.stringify(keys)}`);
      console.log([engine, name, `mouse=${mouse}`, `scale=${(await page.evaluate(() => window.__hyouiLayout.scale)).toFixed(3)}`, ...out].join(' | '));
      await ctx.close(); await kill(id);
    }
  }
  await browser.close();
}

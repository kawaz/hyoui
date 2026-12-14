// 実装後: 非 leader の grid が resize.info で PTY に一致し、端末側の leader が寸法を変えると追従し、
// 枠より大きい grid は縮小、小さい grid は等倍で中央に置かれ、行溢れが無いこと。
// 行溢れの判定: vim (set nu、laststatus=2) は各行に行番号を描くので、表示中の行番号が 1 ずつ増え、
// ステータス行が最終行にあること。claude 風 (inkish) は最後に描いた枠の上辺が ╭…╮ で cols 桁ちょうどであること。
// usage: node t5.mjs [engine,...]
import { launch, BASE, OUT, sleep, spawn, kill, cliResize, log } from './lib.mjs';
const engines = (process.argv[2] ?? 'chromium,webkit').split(',');
const HERE = new URL('.', import.meta.url).pathname.replace(/\/$/, '');
const APPS = {
  vim: ['vim', '-u', 'NONE', '-N', '-n', '-c', 'set nu laststatus=2', 'lines.txt'],
  inkish: ['python3', '-I', `${HERE}/inkish.py`],
};
const SIZES = [[120, 40], [80, 24], [200, 60], [60, 20]];
for (const engine of engines) {
  const browser = await launch(engine);
  for (const width of [390, 770, 1280]) {
    for (const [app, cmd] of Object.entries(APPS)) {
      const id = `t5-${engine}-${width}-${app}`;
      await spawn(id, cmd, 100, 30, false);
      await sleep(400);
      const page = await (await browser.newContext({ viewport: { width, height: 800 } })).newPage();
      await page.goto(`${BASE}/sessions/${id}?embed=1`);
      await page.waitForFunction(() => /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { polling: 100, timeout: 15000 });
      await sleep(800);
      for (const [c, r] of SIZES) {
        await cliResize(id, c, r);
        await sleep(900);
        const st = await page.evaluate(() => {
          const t = window.__hyouiTerm; const b = t.buffer.active;
          const lines = []; for (let i = 0; i < t.rows; i++) lines.push((b.getLine(b.viewportY + i)?.translateToString(true) ?? ''));
          const termEl = document.getElementById('term'); const tb = termEl.getBoundingClientRect(); const cs = getComputedStyle(termEl);
          const v = t.element.getBoundingClientRect();
          const box = { l: tb.left + parseFloat(cs.borderLeftWidth) + parseFloat(cs.paddingLeft), r: tb.right - parseFloat(cs.borderRightWidth) - parseFloat(cs.paddingRight), t: tb.top + parseFloat(cs.borderTopWidth) + parseFloat(cs.paddingTop), b: tb.bottom - parseFloat(cs.borderBottomWidth) - parseFloat(cs.paddingBottom) };
          return { grid: `${t.cols}x${t.rows}`, scale: window.__hyouiLayout.scale, lines, alt: b.type, label: document.getElementById('size').textContent,
            inside: v.left >= box.l - 0.5 && v.right <= box.r + 0.5 && v.top >= box.t - 0.5 && v.bottom <= box.b + 0.5,
            margins: [v.left - box.l, box.r - v.right, v.top - box.t, box.b - v.bottom].map((x) => +x.toFixed(1)) };
        });
        let check;
        if (app === 'vim') {
          const nums = st.lines.map((l) => l.match(/^\s*(\d+) /)?.[1]).filter(Boolean).map(Number);
          const consecutive = nums.every((n, i) => i === 0 || n === nums[i - 1] + 1);
          const status = /lines\.txt/.test(st.lines[r - 2] ?? '') || /lines\.txt/.test(st.lines[r - 1] ?? '');
          check = `numbered=${nums.length} consecutive=${consecutive} statusAtBottom=${status}`;
        } else {
          const top = [...st.lines].reverse().find((l) => l.startsWith('╭')) ?? '';
          check = `boxTop=${top.length === c && top.endsWith('╮') ? 'ok' : JSON.stringify(top.slice(-6)) + '/' + top.length}`;
        }
        const centeredX = Math.abs(st.margins[0] - st.margins[1]) <= 1; const centeredY = Math.abs(st.margins[2] - st.margins[3]) <= 1;
        const pty = await log(id);
        console.log([engine, `w=${width}`, app, `pty=${pty.cols}x${pty.rows}`, `grid=${st.grid}`, `label="${st.label}"`, `scale=${st.scale.toFixed(3)}`, `inside=${st.inside}`, `centered=${centeredX && centeredY}`, `margins=${st.margins}`, check].join(' | '));
        if (c === 120) await page.screenshot({ path: `${OUT}/t5-${engine}-w${width}-${app}-${c}x${r}.png` });
      }
      await page.context().close(); await kill(id);
    }
  }
  await browser.close();
}

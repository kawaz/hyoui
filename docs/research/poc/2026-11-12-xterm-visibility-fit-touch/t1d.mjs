// T1 補: document が hidden の間の resize を F1 が保留し、visible で送ることを、visibilityState の
// 差し替え + visibilitychange の dispatch で確かめる (= ハンドラの論理だけ。本物の背面タブではない)。
import { launch, BASE, sleep, spawn, typeTo, log, clear, kill, termState } from './lib.mjs';
for (const variant of (process.argv[2] ?? 'expose,expose+f1+f2+f5').split(',').map((v) => v.replace(/\+/g, ','))) {
  for (const engine of ['chromium', 'webkit']) {
    const browser = await launch(engine);
    const id = `t1d-${engine}`;
    await spawn(id, ['bash', '--norc', '--noprofile', '-i'], 80, 24);
    await sleep(300); await typeTo(id, 'PS1="$ "; cat lines.txt\r'); await sleep(300);
    const ctx = await browser.newContext({ viewport: { width: 900, height: 600 } });
    const page = await ctx.newPage();
    await page.goto(`${BASE}/sessions/${id}?embed=1&resize=1${variant === 'none' ? '' : '&poc_variant=' + variant}`);
    await page.waitForFunction(() => /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { polling: 100 });
    await sleep(1000);
    await clear(id);
    await page.evaluate(() => { let v = 'hidden'; Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => v }); window.__setVis = (x) => { v = x; document.dispatchEvent(new Event('visibilitychange')); }; window.__setVis('hidden'); });
    await page.setViewportSize({ width: 1300, height: 900 });
    await sleep(800);
    const whileHidden = (await log(id)).resizes.map((r) => `${r.cols}x${r.rows}`);
    await page.evaluate(() => window.__setVis('visible'));
    await sleep(800);
    const after = await termState(page);
    const all = (await log(id)).resizes.map((r) => `${r.cols}x${r.rows}`);
    console.log(variant, engine, `resizes while hidden=[${whileHidden}]`, `after visible=[${all.slice(whileHidden.length)}]`, `grid=${after.grid}`, `proposal=${after.proposal.cols}x${after.proposal.rows}`, `atBottom=${after.atBottom}`);
    await ctx.close(); await kill(id); await browser.close();
  }
}

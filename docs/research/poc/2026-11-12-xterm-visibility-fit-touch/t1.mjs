// T1: 隠れている間にサイズが変わった後、戻した時に何が壊れるか。
// usage: node t1.mjs [variant,...] [engine] [app] [hide]
// 例: node t1.mjs expose chromium all all
import { launch, BASE, OUT, sleep, spawn, typeTo, log, clear, kill, termState } from './lib.mjs';
import { writeFileSync } from 'node:fs';

const variant = process.argv[2] ?? 'expose';
const engines = (process.argv[3] ?? 'chromium,webkit').split(',');
const appArg = process.argv[4] ?? 'all';
const hideArg = process.argv[5] ?? 'all';

const APPS = {
  vim: { cmd: ['vim', '-u', 'NONE', '-N', '-n', '-c', 'set nu', 'lines.txt'], during: null },
  less: { cmd: ['less', 'lines.txt'], during: null },
  bash: { cmd: ['bash', '--norc', '--noprofile', '-i'], init: 'PS1="$ "; cat lines.txt\r', during: 'seq 1 30\r' },
  inkish: { cmd: ['python3', '-I', '__HERE__/inkish.py'], during: null },
  python: { cmd: ['python3', '-q'], init: 'for i in range(60): print(i, "─" * 20, "あいう")\r\r', during: 'print("hidden-output")\r' },
};
const HIDES = ['display', 'pane-display', 'zero', 'none', 'load-display', 'load-zero'];
const apps = appArg === 'all' ? Object.keys(APPS) : appArg.split(',');
const hides = hideArg === 'all' ? HIDES : hideArg.split(',');

const HERE = new URL('.', import.meta.url).pathname.replace(/\/$/, '');
APPS.inkish.cmd[2] = `${HERE}/inkish.py`;
const results = [];
for (const engine of engines) {
  const browser = await launch(engine);
  for (const app of apps) {
    for (const hide of hides) {
      for (const size of [[1200, 800], [560, 360]]) {
        const id = `t1-${engine}-${app}-${hide}-${size[0]}`;
        await spawn(id, APPS[app].cmd, 80, 24);
        await sleep(300);
        if (APPS[app].init) { await typeTo(id, APPS[app].init); await sleep(400); }
        const ctx = await browser.newContext({ viewport: { width: 1400, height: 1000 } });
        const page = await ctx.newPage();
        const src = `/sessions/${id}?embed=1&resize=1${variant === 'none' ? '' : '&poc_variant=' + variant}`;
        const loadHidden = hide.startsWith('load-');
        await page.goto(`${BASE}/poc/host.html?src=${encodeURIComponent(src)}${loadHidden ? '&initial=' + hide.slice(5) : ''}`);
        const frame = await (await page.waitForSelector('#f', { state: 'attached' })).contentFrame();
        // display:none の iframe では rAF が回らないので polling で待つ
        await frame.waitForFunction(() => window.__hyouiTerm && /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { timeout: 15000, polling: 100 });
        await sleep(1200);
        const before = await termState(frame);
        if (!loadHidden) {
          await clear(id);
          await frame.evaluate(() => { if (window.__pocFitLog) window.__pocFitLog.length = 0; });
        }
        if (hide !== 'none' && !loadHidden) await page.evaluate((h) => window.hideIframe(h), hide);
        await sleep(300);
        const hidden = await termState(frame);
        if (hide === 'zero') await sleep(10); // zero は size 自体が隠し方
        await page.evaluate(([w, h]) => window.setPane(w, h), size);
        await sleep(400);
        if (APPS[app].during) await typeTo(id, APPS[app].during);
        await sleep(800);
        const hiddenLog = await log(id);
        const hiddenFit = await frame.evaluate(() => (window.__pocFitLog ? window.__pocFitLog.splice(0) : []));
        if (hide !== 'none') await page.evaluate(() => window.showIframe());
        if (hide === 'load-zero') await page.evaluate(([w, h]) => window.setPane(w, h), size);
        await sleep(1500);
        const after = await termState(frame);
        const afterLog = await log(id);
        const afterFit = await frame.evaluate(() => (window.__pocFitLog ? window.__pocFitLog.splice(0) : []));
        const shot = `${OUT}/t1-${variant.replace(/,/g, '+')}-${engine}-${app}-${hide}-${size[0]}.png`;
        await page.screenshot({ path: shot });
        const r = {
          engine, app, hide, to: size.join('x'), before, hidden, after,
          resizesWhileHidden: hiddenLog.resizes.map((x) => `${x.cols}x${x.rows}`),
          resizesAfterShow: afterLog.resizes.slice(hiddenLog.resizes.length).map((x) => `${x.cols}x${x.rows}`),
          pty: `${afterLog.cols}x${afterLog.rows}`,
          screensFetched: afterLog.screens,
          fitWhileHidden: hiddenFit, fitAfterShow: afterFit, shot,
        };
        results.push(r);
        const ok = after.grid === r.pty && after.domBufMismatch === 0 && after.atBottom && after.proposal && `${after.proposal.cols}x${Math.max(2, after.proposal.rows)}` === after.grid;
        console.log([engine, app, hide, r.to, `before=${before.grid}/${before.cell}`, `hiddenResizes=[${r.resizesWhileHidden}]`, `afterResizes=[${r.resizesAfterShow}]`, `grid=${after.grid}`, `pty=${r.pty}`, `proposal=${after.proposal ? after.proposal.cols + 'x' + after.proposal.rows : after.proposal}`, `cell=${after.cell}`, `paused=${after.paused}`, `dom/buf mismatch=${after.domBufMismatch}`, `domNonEmpty=${after.domNonEmpty}`, `atBottom=${after.atBottom}`, `top="${after.topLine.slice(0, 16)}"`, ok ? 'OK' : 'NG'].join(' | '));
        await ctx.close();
        await kill(id);
      }
    }
  }
  await browser.close();
}
writeFileSync(`${OUT}/t1-${variant.replace(/,/g, '+')}.json`, JSON.stringify(results, null, 1));

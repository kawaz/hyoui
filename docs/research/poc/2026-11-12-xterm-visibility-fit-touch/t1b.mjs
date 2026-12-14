// T1 補: top-level の session ページで、freeze (Chromium の Page.setWebLifecycleState、
// 背面タブの凍結に相当) / DPR 変化 / bfcache 復帰 のそれぞれの間にサイズを変えて戻す。
// usage: node t1b.mjs [variant] [engine,...] [scenario,...]
import { launch, BASE, OUT, sleep, spawn, typeTo, log, clear, kill, termState } from './lib.mjs';

const variant = process.argv[2] ?? 'expose';
const engines = (process.argv[3] ?? 'chromium,webkit').split(',');
const scenarios = (process.argv[4] ?? 'freeze,dpr,bfcache').split(',');
const HERE = new URL('.', import.meta.url).pathname.replace(/\/$/, '');
const APPS = {
  vim: { cmd: ['vim', '-u', 'NONE', '-N', '-n', '-c', 'set nu', 'lines.txt'] },
  bash: { cmd: ['bash', '--norc', '--noprofile', '-i'], init: 'PS1="$ "; cat lines.txt\r', during: 'seq 1 30\r' },
  inkish: { cmd: ['python3', '-I', `${HERE}/inkish.py`] },
};

for (const engine of engines) {
  // bfcache は Playwright 既定の起動引数で無効化されていることがあるので外す
  const browser = await launch(engine, engine === 'chromium' ? { ignoreDefaultArgs: ['--disable-back-forward-cache'] } : {});
  for (const scenario of scenarios) {
    if (engine !== 'chromium' && (scenario === 'freeze' || scenario === 'dpr')) continue; // CDP が要る
    for (const app of Object.keys(APPS)) {
      const id = `t1b-${engine}-${scenario}-${app}`;
      await spawn(id, APPS[app].cmd, 80, 24);
      await sleep(300);
      if (APPS[app].init) { await typeTo(id, APPS[app].init); await sleep(400); }
      const ctx = await browser.newContext({ viewport: { width: 900, height: 600 } });
      const page = await ctx.newPage();
      const events = [];
      await page.exposeFunction('__pocEvent', (e) => events.push(e));
      await page.addInitScript(() => {
        for (const ev of ['visibilitychange', 'pageshow', 'pagehide', 'freeze', 'resume', 'focus', 'blur']) {
          (ev === 'visibilitychange' || ev === 'freeze' || ev === 'resume' ? document : window).addEventListener(ev, (e) => window.__pocEvent?.(`${ev}${e.persisted !== undefined ? ':persisted=' + e.persisted : ''}:${document.visibilityState}`));
        }
      });
      await page.goto(`${BASE}/sessions/${id}?resize=1${variant === 'none' ? '' : '&poc_variant=' + variant}`);
      await page.waitForFunction(() => window.__hyouiTerm && /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { timeout: 15000, polling: 100 });
      await sleep(1200);
      const before = await termState(page);
      await clear(id);
      let note = '';
      if (scenario === 'freeze') {
        const cdp = await ctx.newCDPSession(page);
        await cdp.send('Page.setWebLifecycleState', { state: 'frozen' });
        await page.setViewportSize({ width: 1300, height: 900 });
        if (APPS[app].during) await typeTo(id, APPS[app].during);
        await sleep(1500);
        await cdp.send('Page.setWebLifecycleState', { state: 'active' });
      } else if (scenario === 'dpr') {
        const cdp = await ctx.newCDPSession(page);
        await cdp.send('Emulation.setDeviceMetricsOverride', { width: 1300, height: 900, deviceScaleFactor: 2, mobile: false });
        if (APPS[app].during) await typeTo(id, APPS[app].during);
      } else if (scenario === 'bfcache') {
        await page.goto(`${BASE}/version`);
        await page.setViewportSize({ width: 1300, height: 900 });
        if (APPS[app].during) await typeTo(id, APPS[app].during);
        await sleep(800);
        await page.goBack();
        note = await page.evaluate(() => performance.getEntriesByType('navigation')[0]?.type);
      }
      await sleep(2000);
      const after = await termState(page);
      const l = await log(id);
      const shot = `${OUT}/t1b-${variant.replace(/,/g, '+')}-${engine}-${scenario}-${app}.png`;
      await page.screenshot({ path: shot });
      console.log([engine, scenario, app, `before=${before.grid}`, `resizes=[${l.resizes.map((x) => `${x.cols}x${x.rows}`)}]`, `pty=${l.cols}x${l.rows}`,
        `grid=${after?.grid}`, `proposal=${after?.proposal ? after.proposal.cols + 'x' + after.proposal.rows : after?.proposal}`, `cell=${after?.cell}`,
        `atBottom=${after?.atBottom}`, `dom/buf=${after?.domBufMismatch}`, `ws=${after?.ws}`, `screens=${l.screens}`, `nav=${note}`, `events=${events.join(',')}`].join(' | '));
      await ctx.close();
      await kill(id);
    }
  }
  await browser.close();
}

// 実装後: 自動再取得が無いこと / 表示に戻った時の WS 即時再接続 / bfcache の pagehide→pageshow(persisted) で再接続 /
// 旧 daemon (cap なし) の leader と非 leader の見え方。
import { launch, BASE, OUT, sleep, spawn, typeTo, log, kill, drop, block, conns } from './lib.mjs';
const engine = process.argv[2] ?? 'chromium';
const browser = await launch(engine);
const open = async (id, q = 'embed=1') => {
  const page = await (await browser.newContext({ viewport: { width: 900, height: 600 } })).newPage();
  await page.goto(`${BASE}/sessions/${id}?${q}`);
  await page.waitForFunction(() => /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { polling: 100, timeout: 15000 });
  return page;
};
const wsText = (page) => page.evaluate(() => document.getElementById('wsStatus').textContent);
{
  const id = `t6-${engine}-idle`;
  await spawn(id, ['bash', '--norc', '--noprofile', '-i'], 80, 24, true);
  const page = await open(id);
  await sleep(1000);
  const s0 = (await log(id)).screens;
  await sleep(30000);
  const s1 = (await log(id)).screens;
  console.log(engine, 'no-auto-refetch', `screens at 1s=${s0} at 31s=${s1}`, s0 === s1 ? 'OK' : 'NG');
  await page.context().close(); await kill(id);
}
{
  const id = `t6-${engine}-reconnect`;
  await spawn(id, ['bash', '--norc', '--noprofile', '-i'], 80, 24, true);
  const page = await open(id);
  // backoff を伸ばす: upgrade を断ったまま 3 回切れさせる (1s → 2s → 4s → 8s)
  await block(id, true);
  await drop(id);
  await sleep(7500);
  const before = await wsText(page);
  await block(id, false);
  const t0 = Date.now();
  await page.evaluate(() => { let v = 'hidden'; Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => v }); document.dispatchEvent(new Event('visibilitychange')); v = 'visible'; document.dispatchEvent(new Event('visibilitychange')); });
  await page.waitForFunction(() => /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { polling: 50, timeout: 20000 });
  console.log(engine, 'reconnect-on-show', `while blocked: "${before}"`, `reconnected after ${Date.now() - t0}ms`, `opens=${(await conns(id)).opens}`);
  await page.context().close(); await kill(id);
}
{
  const id = `t6-${engine}-bfcache`;
  await spawn(id, ['bash', '--norc', '--noprofile', '-i'], 80, 24, true);
  const page = await open(id);
  await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: true })));
  await sleep(1500);
  const hidden = await wsText(page);
  const opensHidden = (await conns(id)).opens;
  await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true })));
  await page.waitForFunction(() => /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { polling: 50, timeout: 10000 }).catch(() => {});
  console.log(engine, 'bfcache(pagehide/pageshow persisted, 合成 event)', `after pagehide: "${hidden}" opens=${opensHidden}`, `after pageshow: "${await wsText(page)}" opens=${(await conns(id)).opens}`);
  await page.context().close(); await kill(id);
}
for (const leader of [true, false]) {
  const id = `t6-${engine}-old-${leader}`;
  await spawn(id, ['bash', '--norc', '--noprofile', '-i'], 120, 40, leader, false);
  await sleep(200); await typeTo(id, 'PS1="$ "; seq 1 100\r');
  const page = await open(id, '');
  await sleep(1200);
  const st = await page.evaluate(() => ({ grid: `${window.__hyouiTerm.cols}x${window.__hyouiTerm.rows}`, label: document.getElementById('size').textContent, notice: document.getElementById('sizeNotice').hidden ? null : document.getElementById('sizeNotice').textContent.trim() }));
  const l = await log(id);
  console.log(engine, `old-daemon leader=${leader}`, `pty=${l.cols}x${l.rows}`, JSON.stringify(st));
  await page.screenshot({ path: `${OUT}/t6-${engine}-old-daemon-leader-${leader}.png` });
  await page.context().close(); await kill(id);
}
await browser.close();

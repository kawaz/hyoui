// T1 補: F4 が「利用者が上へ scroll して読んでいる」状態を壊さないか (resize / 隠して戻すで最下端へ飛ばない)
import { launch, BASE, sleep, spawn, typeTo, kill, termState } from './lib.mjs';
const variant = process.argv[2] ?? 'expose,f1,f2,f4';
for (const engine of ['chromium', 'webkit']) {
  const browser = await launch(engine);
  for (const hide of ['none', 'display', 'zero']) {
    const id = `t1c-${engine}-${hide}`;
    await spawn(id, ['bash', '--norc', '--noprofile', '-i'], 80, 24);
    await sleep(300); await typeTo(id, 'PS1="$ "; cat lines.txt\r'); await sleep(400);
    const ctx = await browser.newContext({ viewport: { width: 1400, height: 1000 } });
    const page = await ctx.newPage();
    await page.goto(`${BASE}/poc/host.html?src=${encodeURIComponent(`/sessions/${id}?embed=1&resize=1${variant === 'none' ? '' : '&poc_variant=' + variant}`)}`);
    const frame = await (await page.waitForSelector('#f')).contentFrame();
    await frame.waitForFunction(() => /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { polling: 100 });
    await sleep(1200);
    await page.mouse.move(400, 300);
    await page.mouse.wheel(0, -600);
    await sleep(500);
    const before = await termState(frame);
    if (hide !== 'none') await page.evaluate((h) => window.hideIframe(h), hide);
    await sleep(300);
    await page.evaluate(() => window.setPane(1200, 800));
    await sleep(600);
    if (hide !== 'none') await page.evaluate(() => window.showIframe());
    await sleep(1200);
    const after = await termState(frame);
    console.log(engine, hide, `before vy=${before.viewportY}/base=${before.baseY} atBottom=${before.atBottom}`, `after vy=${after.viewportY}/base=${after.baseY} atBottom=${after.atBottom} top="${after.topLine.slice(0, 12)}"`);
    await ctx.close(); await kill(id);
  }
  await browser.close();
}

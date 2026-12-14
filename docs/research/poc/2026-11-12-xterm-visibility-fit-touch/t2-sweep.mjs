// T2 補: 整数 fontSize ごとの字送りのずれ (dpr 1 / 2)。外枠は十分大きくして縮小はしない。
import { launch, BASE } from './lib.mjs';
const engines = (process.argv[2] ?? 'chromium,webkit').split(',');
for (const engine of engines) {
  const browser = await launch(engine);
  for (const dpr of [1, 2]) {
    const ctx = await browser.newContext({ viewport: { width: 1400, height: 900 }, deviceScaleFactor: dpr });
    const out = [];
    for (const fs of [3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 8.5, 9.75, 11.3]) {
      const page = await ctx.newPage();
      await page.goto(`${BASE}/poc/fit.html`);
      await page.evaluate(() => window.poc.setup({ cols: 160, rows: 40, W: 1390, H: 890, method: 'font' }));
      await page.evaluate((f) => window.poc.measureFont(f), fs);
      const g = (await page.evaluate(() => window.poc.inspect())).glyph;
      out.push(`${fs}:${g.maxDevCells}${g.rowOverflow ? '(ovf' + g.rowOverflow + ')' : ''}`);
      await page.close();
    }
    console.log(engine, `dpr=${dpr}`, 'fontSize:maxDevCells', out.join(' '));
    await ctx.close();
  }
  await browser.close();
}

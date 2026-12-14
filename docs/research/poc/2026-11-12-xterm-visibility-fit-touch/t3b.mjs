// T3 補 (Chromium CDP touch): DECCKM、指の移動量と行数の対応 (端数の持ち越し・折り返し)、
// 出力が流れている最中のスワイプ / tap (= touch target の DOM 差し替え) を見る。
// usage: node t3b.mjs [variant,...]
import { launch, devices, BASE, sleep, spawn, emit, log, clear, kill } from './lib.mjs';

const variants = (process.argv[2] ?? 'expose,touch;expose,touch,rowspe').split(';');
const lines = (n, tag = 'line') => Array.from({ length: n }, (_, i) => `${tag} ${i + 1} ─ あいう ` + 'x'.repeat((i * 7) % 40)).join('\r\n');
const count = (input, re) => (input.map((x) => Buffer.from(x.hex, 'hex').toString('latin1')).join('').match(re) || []).length;

for (const variant of variants) {
  const browser = await launch('chromium');
  const run = async (name, setupSeq, gesture, streaming) => {
    const id = `t3b-${name}`;
    await spawn(id, ['sh', '-c', 'stty raw -echo; exec cat >/dev/null'], 80, 24);
    const ctx = await browser.newContext({ ...devices['Pixel 7'] });
    const page = await ctx.newPage();
    await page.goto(`${BASE}/sessions/${id}?embed=1&resize=1${variant === 'none' ? '' : '&poc_variant=' + variant}`);
    await page.waitForFunction(() => /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { polling: 100 });
    await sleep(800);
    await emit(id, setupSeq);
    await sleep(400);
    await page.evaluate(() => { window.__hyouiTerm.scrollToBottom(); window.__hyouiTerm.blur(); });
    await clear(id);
    const cdp = await ctx.newCDPSession(page);
    const p = await page.evaluate(() => { const r = document.querySelector('.xterm-screen').getBoundingClientRect(); return { x: r.left + Math.min(r.width, innerWidth) / 2, y: r.top + Math.min(r.height, innerHeight - r.top) / 2, cellH: r.height / window.__hyouiTerm.rows }; });
    const vy0 = await page.evaluate(() => window.__hyouiTerm.buffer.active.viewportY);
    let stop = false;
    const streamer = streaming ? (async () => { let i = 0; while (!stop) { await emit(id, `\r\nstream ${i++} ` + 'y'.repeat(30)); await sleep(20); } })() : null;
    const t = (type, x, y) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: type === 'touchEnd' ? [] : [{ x, y }] });
    await t('touchStart', p.x, p.y);
    let y = p.y;
    for (const dy of gesture) { y += dy; await t('touchMove', p.x, y); await sleep(16); }
    await t('touchEnd');
    stop = true; if (streamer) await streamer;
    await sleep(400);
    const st = await page.evaluate(() => ({ vy: window.__hyouiTerm.buffer.active.viewportY, focus: document.activeElement === window.__hyouiTerm.textarea }));
    const l = await log(id);
    const moved = gesture.reduce((a, b) => a + b, 0);
    console.log([variant, name, `finger=${moved}px (${(moved / p.cellH).toFixed(2)} cells, cellH=${p.cellH.toFixed(1)})`,
      `vy${st.vy - vy0 >= 0 ? '+' : ''}${st.vy - vy0}`, `CSI A/B=${count(l.input, /\x1b\[[AB]/g)}`, `SS3 A/B=${count(l.input, /\x1bO[AB]/g)}`,
      `mouse=${count(l.input, /\x1b\[<\d+;\d+;\d+[Mm]/g)}`, `focus=${st.focus}`].join(' | '));
    await ctx.close(); await kill(id);
  };
  const alt = lines(50) + '\x1b[?1049h\x1b[H\x1b[2J' + lines(10, 'alt');
  await run('alt-decckm-swipe-up', alt + '\x1b[?1h', Array(10).fill(-20), false);
  await run('normal-small-steps-down', lines(300), Array(30).fill(5), false);
  await run('normal-down-then-up', lines(300), [...Array(10).fill(20), ...Array(5).fill(-20)], false);
  await run('alt-small-steps-down', alt, Array(30).fill(5), false);
  await run('normal-swipe-down-while-streaming', lines(300), Array(10).fill(20), true);
  await run('alt-swipe-up-while-streaming', alt, Array(10).fill(-20), true);
  await run('tap-while-streaming(1000)', lines(300) + '\x1b[?1000h\x1b[?1006h', [], true);
  await browser.close();
}

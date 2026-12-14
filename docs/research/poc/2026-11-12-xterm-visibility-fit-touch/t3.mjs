// T3: タッチの縦スワイプ / 横スワイプ / tap / 長押しが、PTY 向けに何の bytes を出し、
// 画面・ページがどう動くか。Chromium は CDP の Input.dispatchTouchEvent (ブラウザ本来の
// touch 処理を通る)、WebKit は Playwright の tap だけが本物で、スワイプは JS の合成
// TouchEvent (= ハンドラの論理だけを試す。ブラウザ本来のスクロールは起きない)。
// usage: node t3.mjs [variant] [engine,...] [page: embed|plain]
import { launch, devices, BASE, OUT, sleep, spawn, emit, log, clear, kill } from './lib.mjs';
import { writeFileSync } from 'node:fs';

const variant = process.argv[2] ?? 'expose';
const engines = (process.argv[3] ?? 'chromium,webkit').split(',');
const pageKind = process.argv[4] ?? 'embed';
const MOUSE = { none: '', '1000': '\x1b[?1000h\x1b[?1006h', '1002': '\x1b[?1002h\x1b[?1006h', '1003': '\x1b[?1003h\x1b[?1006h' };
const lines = (n) => Array.from({ length: n }, (_, i) => `line ${i + 1} ─ あいう ` + 'x'.repeat((i * 7) % 40)).join('\r\n');
const BUFS = {
  normal: '\x1b[H\x1b[2J' + lines(300),
  'normal-noscroll': '\x1b[H\x1b[2J' + lines(5),
  alt: lines(300) + '\x1b[?1049h\x1b[H\x1b[2J' + lines(10),
};
const GESTURES = ['swipe-up', 'swipe-down', 'swipe-left', 'tap', 'longpress'];

function describe(input) {
  const s = input.map((x) => Buffer.from(x.hex, 'hex').toString('latin1')).join('');
  if (!s) return '0B';
  const mouse = (s.match(/\x1b\[<\d+;\d+;\d+[Mm]|\x1b\[M.../g) || []).length;
  const up = (s.match(/\x1b[\[O]A/g) || []).length;
  const down = (s.match(/\x1b[\[O]B/g) || []).length;
  const parts = [`${s.length}B`];
  if (mouse) parts.push(`mouse×${mouse}`);
  if (up) parts.push(`↑×${up}`);
  if (down) parts.push(`↓×${down}`);
  if (!mouse && !up && !down) parts.push(JSON.stringify(s.slice(0, 30)));
  return parts.join(' ');
}

const results = [];
for (const engine of engines) {
  const browser = await launch(engine);
  const device = engine === 'webkit' ? devices['iPhone 15'] : devices['Pixel 7'];
  for (const [mname, mseq] of Object.entries(MOUSE)) {
    for (const [bname, bseq] of Object.entries(BUFS)) {
      const id = `t3-${engine}-${mname}-${bname}`;
      await spawn(id, ['sh', '-c', 'stty raw -echo; exec cat >/dev/null'], 80, 24);
      await sleep(200);
      const ctx = await browser.newContext({ ...device });
      const page = await ctx.newPage();
      // T3_QUERY で追加の query (例: 縮小表示 'embed=1&poc_pty=200x60&') を与えられる
      const q = process.env.T3_QUERY ?? (pageKind === 'embed' ? 'embed=1&resize=1&' : '');
      await page.goto(`${BASE}/sessions/${id}?${q}${variant === 'none' ? '' : 'poc_variant=' + variant}`);
      await page.waitForFunction(() => window.__hyouiTerm && /connected/.test(document.getElementById('wsStatus')?.textContent || ''), null, { timeout: 15000, polling: 100 });
      await sleep(800);
      await emit(id, bseq + mseq);
      await sleep(500);
      const cdp = engine === 'chromium' ? await ctx.newCDPSession(page) : null;
      const row = { engine, mouse: mname, buf: bname, g: {} };
      for (const g of GESTURES) {
        // 毎回最下端・ページ先頭・focus 無しから始める
        await page.evaluate(() => { const t = window.__hyouiTerm; t.scrollToBottom(); t.blur(); window.scrollTo(0, 0); document.getElementById('term').scrollLeft = 0; });
        await sleep(100);
        await clear(id);
        const st0 = await page.evaluate(() => ({ vy: window.__hyouiTerm.buffer.active.viewportY, sy: window.scrollY, sl: document.getElementById('term').scrollLeft }));
        const box = await page.evaluate(() => { const r = document.querySelector('.xterm-screen').getBoundingClientRect(); return { x: r.left + Math.min(r.width, innerWidth) / 2, y: r.top + Math.min(r.height, innerHeight - r.top) / 2 }; });
        const { x, y } = box;
        const path = { 'swipe-up': [0, -200], 'swipe-down': [0, 200], 'swipe-left': [-200, 0] }[g];
        if (cdp) {
          const t = (type, px, py) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: type === 'touchEnd' ? [] : [{ x: px, y: py }] });
          await t('touchStart', x, y);
          if (path) { for (let i = 1; i <= 10; i++) { await t('touchMove', x + path[0] * i / 10, y + path[1] * i / 10); await sleep(16); } }
          else if (g === 'longpress') await sleep(900);
          await t('touchEnd');
        } else if (g === 'tap') {
          await page.touchscreen.tap(x, y);
        } else {
          // WebKit: 合成 TouchEvent (ブラウザ本来のスクロール・互換 mouse は起きない)
          await page.evaluate(async ({ x, y, path, hold }) => {
            const target = document.elementFromPoint(x, y);
            // macOS の WebKit では Touch / TouchEvent の constructor が使えないので、
            // touches 等を持たせた素の Event を投げる (ハンドラが読む field だけを持つ)
            const mk = (type, px, py) => {
              const touch = { identifier: 1, target, clientX: px, clientY: py, pageX: px + scrollX, pageY: py + scrollY };
              const list = type === 'touchend' ? [] : [touch];
              const ev = new Event(type, { bubbles: true, cancelable: true, composed: true });
              Object.defineProperties(ev, { touches: { value: list }, targetTouches: { value: list }, changedTouches: { value: [touch] } });
              target.dispatchEvent(ev);
            };
            mk('touchstart', x, y);
            if (path) for (let i = 1; i <= 10; i++) { mk('touchmove', x + path[0] * i / 10, y + path[1] * i / 10); await new Promise((r) => setTimeout(r, 16)); }
            else await new Promise((r) => setTimeout(r, hold));
            mk('touchend', x + (path ? path[0] : 0), y + (path ? path[1] : 0));
          }, { x, y, path, hold: g === 'longpress' ? 900 : 0 });
        }
        await sleep(400);
        const st1 = await page.evaluate(() => ({ vy: window.__hyouiTerm.buffer.active.viewportY, sy: window.scrollY, sl: document.getElementById('term').scrollLeft, focus: document.activeElement === window.__hyouiTerm.textarea, sel: window.__hyouiTerm.hasSelection() }));
        const l = await log(id);
        row.g[g] = `${describe(l.input)} vy${st1.vy - st0.vy >= 0 ? '+' : ''}${st1.vy - st0.vy} page${st1.sy - st0.sy} hpan${st1.sl - st0.sl}${st1.focus ? ' focus' : ''}${st1.sel ? ' sel' : ''}`;
      }
      results.push(row);
      console.log([engine, mname, bname, ...GESTURES.map((g) => `${g}: ${row.g[g]}`)].join(' | '));
      await ctx.close();
      await kill(id);
    }
  }
  await browser.close();
}
writeFileSync(`${OUT}/t3-${variant.replace(/,/g, '+')}-${pageKind}.json`, JSON.stringify(results, null, 1));

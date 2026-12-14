// 計測スクリプト共通部。playwright-core は PLAYWRIGHT_CORE (index.mjs の絶対パス) で渡す。
// 出力 (スクリーンショット等) は OUT_DIR に書く。
const pw = await import(process.env.PLAYWRIGHT_CORE);
export const { chromium, webkit, devices } = pw;
export const BASE = process.env.POC_BASE ?? 'http://127.0.0.1:47811';
export const OUT = process.env.OUT_DIR ?? '.';

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function launch(name, opts = {}) {
  const engine = name === 'webkit' ? webkit : chromium;
  return engine.launch({ headless: true, ...opts });
}

export async function api(path, body) {
  const r = await fetch(BASE + path, body === undefined ? {} : { method: 'POST', body: typeof body === 'string' ? body : JSON.stringify(body) });
  return r.json();
}

export const spawn = (id, cmd, cols = 80, rows = 24, leader = true, notify = true) => api('/debug/spawn', { id, cmd, cols, rows, leader, notify });
export const cliResize = (id, cols, rows) => api(`/debug/resize/${id}`, { cols, rows });
export const typeTo = (id, text) => api(`/debug/type/${id}`, text);
export const log = (id) => api(`/debug/log/${id}`);
export const clear = (id) => api(`/debug/clear/${id}`);
export const emit = (id, text) => api(`/debug/emit/${id}`, text);
export const drop = (id) => api(`/debug/drop/${id}`, {});
export const block = (id, b) => api(`/debug/block/${id}`, { block: b });
export const conns = (id) => api(`/debug/conns/${id}`);
export const kill = (id) => api(`/debug/kill/${id}`);

// session ページ (frame でも page でもよい) の xterm 状態。内部 API は観測のためだけに読む。
export async function termState(target) {
  return target.evaluate(() => {
    const t = window.__hyouiTerm;
    if (!t) return null;
    const core = t._core;
    const rs = core._renderService;
    const buf = t.buffer.active;
    const bufLines = [];
    for (let i = 0; i < t.rows; i++) {
      const l = buf.getLine(buf.viewportY + i);
      bufLines.push(l ? l.translateToString(true) : '');
    }
    const domLines = [...document.querySelectorAll('.xterm-rows > div')].map((d) => d.textContent.replace(/ /g, ' ').trimEnd());
    const termEl = document.getElementById('term');
    const scr = document.querySelector('.xterm-screen');
    const mismatched = bufLines.reduce((n, l, i) => n + (l.trimEnd() !== (domLines[i] ?? '') ? 1 : 0), 0);
    let proposal = null;
    // 実装後の session.js は window.__hyouiLayout.proposeGrid()、PoC の variant は __pocFit
    try { proposal = window.__hyouiLayout ? window.__hyouiLayout.proposeGrid() : window.__pocFit ? window.__pocFit.proposeDimensions() : null; } catch (_e) {}
    return {
      vis: document.visibilityState,
      inner: `${innerWidth}x${innerHeight}`,
      grid: `${t.cols}x${t.rows}`,
      cell: `${rs.dimensions.css.cell.width.toFixed(2)}x${rs.dimensions.css.cell.height.toFixed(2)}`,
      charW: core._charSizeService.width,
      hasValidSize: core._charSizeService.hasValidSize,
      paused: rs._isPaused,
      needsFullRefresh: rs._needsFullRefresh,
      termRect: termEl ? `${Math.round(termEl.getBoundingClientRect().width)}x${Math.round(termEl.getBoundingClientRect().height)}` : null,
      screenRect: scr ? `${Math.round(scr.getBoundingClientRect().width)}x${Math.round(scr.getBoundingClientRect().height)}` : null,
      domRows: domLines.length,
      domNonEmpty: domLines.filter((l) => l.trim()).length,
      bufNonEmpty: bufLines.filter((l) => l.trim()).length,
      domBufMismatch: mismatched,
      size: document.getElementById('size')?.textContent,
      ws: document.getElementById('wsStatus')?.textContent,
      proposal,
      scale: window.__hyouiLayout ? window.__hyouiLayout.scale : null,
      atBottom: buf.viewportY === buf.baseY,
      viewportY: buf.viewportY, baseY: buf.baseY,
      cursorLine: (buf.getLine(buf.baseY + buf.cursorY)?.translateToString(true) ?? '').trimEnd().slice(0, 40),
      topLine: (bufLines[0] ?? '').slice(0, 40),
    };
  });
}

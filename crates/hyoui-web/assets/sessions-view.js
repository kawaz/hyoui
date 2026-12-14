// hyoui web — session 一覧の表示文字列・絞り込み・並べ替え。
//
// DOM に触れない純粋関数だけを置く。一覧ページ (index.js) はここで作った表示文字列を
// そのままセルに書き、絞り込みも同じ文字列で判定する。表示と照合が別々の整形を
// 持つと「見えている文字で探しても当たらない」ずれが生まれるため、整形の正本を
// ここ 1 か所にする。
//
// `node --test` から読めるよう、`module.exports` と `window` の両方に出す。
(() => {
  // 列の並び。`key` は API のフィールドではなく表示列の名前で、sort key も兼ねる。
  const COLUMNS = ['session_id', 'status', 'argv', 'cwd', 'uptime', 'clients', 'suspend', 'version'];

  // 状態の名前。`stopped` は daemon が live と答えつつ子が SIGSTOP 中の行も含む。
  function statusOf(session) {
    if (session.status === 'stopped' || session.child_stopped === true) return 'stopped';
    return typeof session.status === 'string' && session.status !== '' ? session.status : 'unknown';
  }

  // session ページへ遷移できる状態か (= daemon が応答している)。
  function isOpenable(session) {
    const status = statusOf(session);
    return status === 'live' || status === 'stopped';
  }

  // 起動からの経過を短く書く ("3d 4h" / "5h 12m" / "42m" / "18s")。
  // 一覧を目で追うための粒度で、時計としては使わない。
  function formatUptime(startedUnixMs, nowMs) {
    if (typeof startedUnixMs !== 'number' || !(startedUnixMs > 0)) return '';
    const sec = Math.max(0, Math.floor((nowMs - startedUnixMs) / 1000));
    const d = Math.floor(sec / 86400);
    const h = Math.floor((sec % 86400) / 3600);
    const m = Math.floor((sec % 3600) / 60);
    if (d > 0) return `${d}d ${h}h`;
    if (h > 0) return `${h}h ${m}m`;
    if (m > 0) return `${m}m`;
    return `${sec}s`;
  }

  function text(value) {
    return typeof value === 'string' ? value : '';
  }

  // 1 行分の表示文字列。値が無いセルは空文字列 (= 画面ではダッシュの飾りだけを出し、
  // 照合の対象にしない)。
  //
  // argv 列は、daemon が応答しない行 (stale / error / no-response) では argv の代わりに
  // 理由 (`reason`) を出す。その行で読める情報はそれしかないため。
  function displayCells(session, nowMs) {
    const argv = Array.isArray(session.argv) ? session.argv.map(String).join(' ') : '';
    return {
      session_id: text(session.session_id),
      status: statusOf(session),
      argv: argv !== '' ? argv : text(session.reason),
      cwd: text(session.cwd),
      uptime: formatUptime(session.started_unix_ms, nowMs),
      clients: typeof session.clients === 'number' ? String(session.clients) : '',
      suspend: text(session.on_child_suspend),
      version: text(session.daemon_version),
    };
  }

  // 大文字小文字を区別しないための畳み込み。照合と一致範囲の計算はどちらもこれを通す。
  //
  // 1 文字ずつ小文字にし、畳み込んだ文字列の各位置が元の文字列のどこから来たかを
  // 持つ。文字列全体の toLowerCase() は使わない: 長さが変わる文字 (İ → i̇) で位置が
  // ずれ、文脈で形が変わる文字 (語末の Σ → ς) で 1 文字ずつの結果と食い違うため。
  function foldCase(text) {
    let folded = '';
    const starts = [];
    const ends = [];
    let offset = 0;
    for (const ch of text) {
      const lower = ch.toLowerCase();
      for (let i = 0; i < lower.length; i++) {
        starts.push(offset);
        ends.push(offset + ch.length);
      }
      folded += lower;
      offset += ch.length;
    }
    return { folded, starts, ends };
  }

  // クエリを語に分ける。空白 (全角空白を含む) 区切りで、語は畳み込んだ形で返す。
  function parseQuery(query) {
    if (typeof query !== 'string') return [];
    return query.split(/\s+/u).filter((term) => term !== '').map((term) => foldCase(term).folded);
  }

  // 全ての語が、行のどれかのセルに部分一致すれば該当。語が無ければ全行が該当。
  // 語は空白を含まないので、セルをまたいだ一致は起きない。
  function matchesTerms(cells, terms) {
    if (terms.length === 0) return true;
    const folded = COLUMNS.map((key) => foldCase(cells[key]).folded);
    return terms.every((term) => folded.some((text) => text.includes(term)));
  }

  function matchesQuery(cells, query) {
    return matchesTerms(cells, parseQuery(query));
  }

  // セルの文字列のうち、語に一致する範囲 ([start, end) の UTF-16 位置、元の文字列基準)。
  // 全ての語の全ての出現を集め、重なる・接する範囲はまとめて、先頭から順に返す。
  // 語の 1 つでも当たれば範囲が返る (行が該当するかは matchesTerms が決める)。
  function matchRanges(text, terms) {
    if (typeof text !== 'string' || text === '' || terms.length === 0) return [];
    const { folded, starts, ends } = foldCase(text);
    const found = [];
    for (const term of terms) {
      if (term === '') continue;
      for (let at = folded.indexOf(term); at !== -1; at = folded.indexOf(term, at + 1)) {
        found.push([starts[at], ends[at + term.length - 1]]);
      }
    }
    found.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
    const merged = [];
    for (const [start, end] of found) {
      const last = merged[merged.length - 1];
      if (last && start <= last[1]) last[1] = Math.max(last[1], end);
      else merged.push([start, end]);
    }
    return merged;
  }

  // 状態の並べ替え順。動いているもの → 止まっているもの → 応答の無いもの。
  const STATUS_RANK = { live: 0, stopped: 1, 'no-response': 2, error: 3, stale: 4 };

  // 並べ替えの比較値。数値の列は数値で、文字列の列は小文字で比べる。
  // uptime は経過時間の長さで比べる (= started_unix_ms の大小とは逆向き)。
  function sortValue(session, key, nowMs) {
    switch (key) {
      case 'status': {
        const rank = STATUS_RANK[statusOf(session)];
        return rank === undefined ? Object.keys(STATUS_RANK).length : rank;
      }
      case 'uptime':
        return typeof session.started_unix_ms === 'number' && session.started_unix_ms > 0
          ? nowMs - session.started_unix_ms
          : -1;
      case 'clients':
        return typeof session.clients === 'number' ? session.clients : -1;
      default:
        return (displayCells(session, nowMs)[key] ?? '').toLowerCase();
    }
  }

  // `key` が null ならサーバの返した順のまま。安定ソートなので同値は元の順を保つ。
  function sortSessions(list, key, ascending, nowMs) {
    if (key === null || !COLUMNS.includes(key)) return list.slice();
    const dir = ascending ? 1 : -1;
    return list.slice().sort((a, b) => {
      const va = sortValue(a, key, nowMs);
      const vb = sortValue(b, key, nowMs);
      if (va < vb) return -dir;
      if (va > vb) return dir;
      return 0;
    });
  }

  const api = {
    COLUMNS,
    statusOf,
    isOpenable,
    formatUptime,
    displayCells,
    foldCase,
    parseQuery,
    matchesTerms,
    matchesQuery,
    matchRanges,
    sortSessions,
  };

  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  if (typeof window !== 'undefined') window.hyouiSessionsView = api;
})();

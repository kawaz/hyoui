// hyoui web — session 一覧ページ。
//
// 一覧はページを開いた時と「一覧を更新」を押した時にだけ取得する。絞り込みと
// 並べ替えは手元の直近の取得結果に対して行い、再取得しない。
(() => {
  // gateway のマウント先は JS が location から 1 回決める (DR-0035 決定 6)。
  const { indexEndpoint, resolve } = window.hyouiContract;
  const ENDPOINT = indexEndpoint();
  const VIEW = window.hyouiSessionsView;

  // 認証 (DR-0036)。一覧は `/api/*` なので登録済みの端末でしか読めない。401 は
  // ページ内 overlay のログイン UI で受ける (= redirect しない、決定 1)。
  const AUTH = window.hyouiAuth.createAuth(ENDPOINT);

  const tbody = document.querySelector('#sessions tbody');
  const headers = document.querySelectorAll('#sessions thead th[data-sort]');
  const queryEl = document.getElementById('query');
  const countEl = document.getElementById('count');
  const statusEl = document.getElementById('status');
  const emptyEl = document.getElementById('empty');
  const refreshBtn = document.getElementById('refresh');
  const reloadBtn = document.getElementById('reload');

  // クエリと並べ替えはタブ内で保つ。PWA には戻るボタンが無く、session ページの
  // 「← sessions」は通常の遷移なので、保存しないと戻るたびに消える。
  const STORE_KEY = 'hyoui.index.view';

  function loadView() {
    try {
      const saved = JSON.parse(sessionStorage.getItem(STORE_KEY) ?? 'null');
      if (saved && typeof saved === 'object') {
        return {
          query: typeof saved.query === 'string' ? saved.query : '',
          sortKey: VIEW.COLUMNS.includes(saved.sortKey) ? saved.sortKey : null,
          sortAsc: saved.sortAsc !== false,
        };
      }
    } catch (_e) {
      // 読めない保存値は捨てて既定から始める。
    }
    return { query: '', sortKey: null, sortAsc: true };
  }

  function saveView() {
    try {
      sessionStorage.setItem(STORE_KEY, JSON.stringify(view));
    } catch (_e) {
      // 保存できない環境ではタブ内保持を諦める (表示には影響しない)。
    }
  }

  const view = loadView();
  // 直近の取得結果。null は「まだ 1 度も取れていない」。
  let sessions = null;
  // 取得した時刻。uptime はこの時点の値で表示する (= 表示中の一覧は 1 時点の写し)。
  let fetchedAtMs = 0;
  let fetching = false;

  queryEl.value = view.query;

  function sessionHref(session) {
    return resolve(ENDPOINT, 'sessions/' + encodeURIComponent(session.session_id));
  }

  // クエリに一致した文字の塗り (CSS Custom Highlight API)。DOM を書き換えずに
  // 範囲だけを登録するので、リンクやセルの構造に触れない。
  const HIGHLIGHT_NAME = 'hyoui-match';
  const canHighlight = typeof CSS !== 'undefined' && 'highlights' in CSS && typeof Highlight === 'function';

  // 1 セル。中身は横スクロールする箱に入れ、折り返さず、省略記号も出さない。
  // `text` はセルの表示文字列で、照合と一致範囲はこれに対して求める。
  // 一致があればセルに印 (has-match) を付け、一致範囲の Range を `found` に足す。
  function cell(key, text, content, extraClass, terms, found) {
    const td = document.createElement('td');
    td.className = 'c-' + key + (extraClass ? ' ' + extraClass : '');
    const box = document.createElement('div');
    box.className = 'cell';
    if (content === null) {
      if (text === '') td.classList.add('is-empty');
      box.textContent = text;
    } else {
      box.append(content);
    }
    td.append(box);
    const ranges = VIEW.matchRanges(text, terms);
    if (ranges.length > 0) {
      td.classList.add('has-match');
      // セルの文字列は 1 つのテキストノードに入っている (textContent で入れるため)。
      const node = document.createTreeWalker(box, NodeFilter.SHOW_TEXT).nextNode();
      if (node && node.data === text) {
        for (const [start, end] of ranges) {
          const range = new Range();
          range.setStart(node, start);
          range.setEnd(node, end);
          found.push(range);
        }
      }
    }
    return td;
  }

  function renderRow(session, terms, found) {
    const cells = VIEW.displayCells(session, fetchedAtMs);
    const status = cells.status;
    const tr = document.createElement('tr');
    tr.dataset.status = status;

    let idContent = null;
    if (VIEW.isOpenable(session)) {
      const a = document.createElement('a');
      a.href = sessionHref(session);
      a.textContent = cells.session_id;
      idContent = a;
    }

    const statusLabel = document.createElement('span');
    statusLabel.className = 'status-label';
    statusLabel.dataset.status = status;
    statusLabel.textContent = status;

    const hasArgv = Array.isArray(session.argv) && session.argv.length > 0;
    const startedTitle = typeof session.started_unix_ms === 'number' && session.started_unix_ms > 0
      ? 'started ' + new Date(session.started_unix_ms).toISOString()
      : '';

    const tds = [
      cell('session_id', cells.session_id, idContent, '', terms, found),
      cell('status', cells.status, statusLabel, '', terms, found),
      cell('argv', cells.argv, null, hasArgv ? '' : 'is-reason', terms, found),
      cell('cwd', cells.cwd, null, '', terms, found),
      cell('uptime', cells.uptime, null, '', terms, found),
      cell('clients', cells.clients, null, '', terms, found),
      cell('suspend', cells.suspend, null, '', terms, found),
      cell('version', cells.version, null, '', terms, found),
    ];
    if (startedTitle) tds[4].title = startedTitle;
    tr.append(...tds);
    return tr;
  }

  // ヘッダの矢印と aria-sort を現在の並べ替えに合わせる。
  function syncHeaders() {
    for (const th of headers) {
      const active = th.dataset.sort === view.sortKey;
      th.setAttribute('aria-sort', active ? (view.sortAsc ? 'ascending' : 'descending') : 'none');
    }
  }

  function render() {
    syncHeaders();
    if (sessions === null) return;
    const terms = VIEW.parseQuery(view.query);
    const shown = VIEW.sortSessions(sessions, view.sortKey, view.sortAsc, fetchedAtMs)
      .filter((s) => VIEW.matchesTerms(VIEW.displayCells(s, fetchedAtMs), terms));

    const found = [];
    tbody.replaceChildren(...shown.map((s) => renderRow(s, terms, found)));
    if (canHighlight) {
      if (found.length > 0) CSS.highlights.set(HIGHLIGHT_NAME, new Highlight(...found));
      else CSS.highlights.delete(HIGHLIGHT_NAME);
    }
    countEl.textContent = `${shown.length} / ${sessions.length} 件`;

    if (sessions.length === 0) {
      emptyEl.replaceChildren(
        'session はありません。',
        document.createElement('br'),
        Object.assign(document.createElement('code'), { textContent: 'hyoui run <cmd>' }),
        ' で起動すると、ここに並びます。',
      );
      emptyEl.hidden = false;
    } else if (shown.length === 0) {
      emptyEl.replaceChildren(
        'クエリに一致する session はありません。',
        document.createElement('br'),
        'クエリを変えるか消してください。',
      );
      emptyEl.hidden = false;
    } else {
      emptyEl.hidden = true;
    }
    document.body.dataset.listState = sessions.length === 0 ? 'none' : shown.length === 0 ? 'unmatched' : 'shown';
  }

  // index ページは WS を持たないので、世代の検出点は `/version` の protocol になる
  // (DR-0035 決定 3)。一覧の取得と同じ時に確かめる。
  async function fetchProtocol() {
    try {
      const r = await fetch(resolve(ENDPOINT, 'version'), { cache: 'no-store' });
      if (!r.ok) return;
      const info = await r.json();
      window.hyouiContract.reportGatewayProtocol(info.protocol);
    } catch (_e) {
      // best-effort。取れなければ判定しない (= 帯を出さない)。
    }
  }

  function timeText(date) {
    return date.toLocaleTimeString('ja-JP', { hour12: false });
  }

  async function fetchSessions() {
    if (fetching) return;
    fetching = true;
    refreshBtn.disabled = true;
    statusEl.classList.remove('is-error');
    statusEl.textContent = '取得中';
    fetchProtocol();
    try {
      const r = await AUTH.fetch('api/sessions', { cache: 'no-store' });
      if (!r.ok) throw await window.hyouiContract.httpError(r);
      const list = await r.json();
      sessions = Array.isArray(list) ? list : [];
      fetchedAtMs = Date.now();
      render();
      statusEl.textContent = `${timeText(new Date(fetchedAtMs))} に取得`;
    } catch (e) {
      statusEl.classList.add('is-error');
      statusEl.textContent = `取得できません: ${e.message}`;
    } finally {
      fetching = false;
      refreshBtn.disabled = false;
    }
  }

  // ヘッダで並べ替え。同じ列をもう 1 度押すと昇順と降順が入れ替わる。
  for (const th of headers) {
    th.querySelector('button').addEventListener('click', () => {
      const key = th.dataset.sort;
      if (view.sortKey === key) view.sortAsc = !view.sortAsc;
      else { view.sortKey = key; view.sortAsc = true; }
      saveView();
      render();
    });
  }

  queryEl.addEventListener('input', () => {
    view.query = queryEl.value;
    saveView();
    render();
  });

  refreshBtn.addEventListener('click', fetchSessions);
  // ページ全体の再読み込み。アドレスバーの無い PWA (standalone) で、版の入れ替わり後に
  // 新しい assets を読み直す手段。一覧の再取得 (refresh) とは別物。
  reloadBtn.addEventListener('click', () => location.reload());

  // 戻る操作で bfcache から復元された時は、開き直しとして一覧を取り直す。
  window.addEventListener('pageshow', (event) => {
    if (event.persisted) fetchSessions();
  });

  syncHeaders();
  fetchSessions();

  // 招待 URL (`<endpoint>#register=<jwt>`) で開かれたら登録 UI を出す (DR-0036 決定 2)。
  // fragment は server に送られないので、ここで読むのが唯一の経路である。
  // 招待 URL でなければ `null` が返る (= 何もしない)。
  const pendingRegistration = AUTH.registerFromFragment();
  if (pendingRegistration) {
    pendingRegistration.catch((error) => {
      console.error('hyoui: registration failed', error);
    });
  }
})();

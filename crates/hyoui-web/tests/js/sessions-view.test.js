// session 一覧の絞り込み・並べ替え・表示文字列 (`assets/sessions-view.js`)。
//
// 一覧ページの絞り込みは「その行に表示されている文字列」に対する部分一致で、
// 空白区切りの語は AND、大文字小文字は区別しない。表示文字列を作る関数と照合の
// 関数を同じ module から読み、表示と照合がずれないことをここで固定する。
// assets 側を本物のまま読む (= 写しを作らない)。

const test = require('node:test');
const assert = require('node:assert/strict');

const {
  COLUMNS,
  displayCells,
  foldCase,
  formatUptime,
  isOpenable,
  matchesQuery,
  matchesTerms,
  matchRanges,
  parseQuery,
  sortSessions,
  statusOf,
} = require('../../assets/sessions-view.js');

const NOW = Date.UTC(2026, 10, 12, 12, 0, 0);

function live(overrides = {}) {
  return {
    session_id: '0f3a9c2e-1b2c-4d5e-8f90-a1b2c3d4e5f6',
    status: 'live',
    started_unix_ms: NOW - (5 * 3600 + 12 * 60) * 1000,
    cwd: '/Users/me/src/プロジェクト',
    argv: ['claude', '--resume'],
    clients: 1,
    child_stopped: false,
    on_child_suspend: 'notify',
    daemon_version: '0.16.5',
    tags: {},
    ...overrides,
  };
}

function matches(session, query) {
  return matchesQuery(displayCells(session, NOW), query);
}

// ---- クエリの分解 ----

test('空白で語に分け、前後と連続の空白・全角空白は区切りとして捨てる', () => {
  assert.deepEqual(parseQuery('  foo   bar\tbaz  '), ['foo', 'bar', 'baz']);
  assert.deepEqual(parseQuery('foo　bar'), ['foo', 'bar']);
  assert.deepEqual(parseQuery(''), []);
  assert.deepEqual(parseQuery('   '), []);
});

test('語は小文字にそろえる', () => {
  assert.deepEqual(parseQuery('Claude RESUME'), ['claude', 'resume']);
});

// ---- 照合 ----

test('空のクエリと空白だけのクエリは全行に該当する', () => {
  assert.equal(matches(live(), ''), true);
  assert.equal(matches(live(), '   '), true);
  assert.equal(matches({ session_id: 'x', status: 'stale', reason: 'gone' }, ''), true);
});

test('空白区切りの語は AND で、語の順は問わない', () => {
  const s = live();
  assert.equal(matches(s, 'claude live'), true);
  assert.equal(matches(s, 'live claude'), true);
  assert.equal(matches(s, 'claude vim'), false);
});

test('大文字小文字を区別しない (クエリ側も表示側も)', () => {
  assert.equal(matches(live(), 'CLAUDE'), true);
  assert.equal(matches(live({ cwd: '/Users/Me/Work' }), 'users/me/work'), true);
});

test('部分一致で、語が別々のセルに当たってもよい', () => {
  assert.equal(matches(live(), 'resu 0f3a'), true);
  assert.equal(matches(live(), 'プロジェ'), true);
});

test('argv は要素を空白で連結した表示文字列で照合する', () => {
  const s = live({ argv: ['vim', '-u', 'NONE', 'README.md'] });
  assert.equal(matches(s, 'u none'), true);
  assert.equal(matches(s, '-u'), true);
  // 語は空白を含まないので、"vim -u" は "vim" AND "-u" と同じ
  assert.equal(matches(s, 'vim -u'), true);
});

test('照合は表示文字列に対して行い、表示していない生の値には当たらない', () => {
  const s = live();
  // uptime は "5h 12m" と表示する
  assert.equal(displayCells(s, NOW).uptime, '5h 12m');
  assert.equal(matches(s, '5h'), true);
  // started_unix_ms の生の数値は表示していない
  assert.equal(matches(s, String(s.started_unix_ms).slice(0, 6)), false);
  // socket_path / tags は表示していない
  assert.equal(matches(live({ socket_path: '/run/hyoui/zzz.sock' }), 'zzz'), false);
  assert.equal(matches(live({ tags: { project: 'zzz' } }), 'zzz'), false);
});

test('セルの境界をまたいだ一致はしない', () => {
  // session_id の末尾と status の頭をつないだ文字列
  assert.equal(matches(live(), 'e5f6live'), false);
});

test('status は表示する名前で照合する (child_stopped の行は stopped)', () => {
  const s = live({ child_stopped: true });
  assert.equal(displayCells(s, NOW).status, 'stopped');
  assert.equal(matches(s, 'stopped'), true);
  assert.equal(matches(s, 'live'), false);
});

test('daemon が応答しない行は argv の列に reason を表示し、それで照合する', () => {
  const stale = { session_id: 'aaaa', status: 'stale', reason: 'socket not found' };
  const cells = displayCells(stale, NOW);
  assert.equal(cells.argv, 'socket not found');
  assert.equal(cells.cwd, '');
  assert.equal(cells.uptime, '');
  assert.equal(matches(stale, 'SOCKET stale'), true);
});

test('値の無いセルは空文字列で、どの語にも当たらない', () => {
  const cells = displayCells({ session_id: 'bbbb', status: 'error' }, NOW);
  for (const key of ['argv', 'cwd', 'uptime', 'clients', 'suspend', 'version']) {
    assert.equal(cells[key], '', key);
  }
  assert.equal(matchesQuery(cells, '-'), false);
  assert.equal(matchesQuery(cells, 'undefined'), false);
  assert.equal(matchesQuery(cells, 'null'), false);
});

test('displayCells は全ての列を持つ', () => {
  assert.deepEqual(Object.keys(displayCells(live(), NOW)).sort(), [...COLUMNS].sort());
});

// ---- 状態 ----

test('session ページへ遷移できるのは live と stopped の行だけ', () => {
  assert.equal(isOpenable(live()), true);
  assert.equal(isOpenable(live({ child_stopped: true })), true);
  assert.equal(isOpenable(live({ status: 'stopped' })), true);
  for (const status of ['stale', 'error', 'no-response']) {
    assert.equal(isOpenable({ session_id: 'c', status }), false, status);
    assert.equal(statusOf({ session_id: 'c', status }), status);
  }
});

test('uptime の書式', () => {
  assert.equal(formatUptime(NOW - 18 * 1000, NOW), '18s');
  assert.equal(formatUptime(NOW - 42 * 60 * 1000, NOW), '42m');
  assert.equal(formatUptime(NOW - (3 * 86400 + 4 * 3600) * 1000, NOW), '3d 4h');
  assert.equal(formatUptime(undefined, NOW), '');
  assert.equal(formatUptime(0, NOW), '');
});

// ---- 並べ替え ----

const LIST = [
  live({ session_id: 'b', argv: ['vim'], clients: 2, started_unix_ms: NOW - 60_000 }),
  { session_id: 'c', status: 'stale', reason: 'gone' },
  live({ session_id: 'a', argv: ['Bash'], clients: 0, started_unix_ms: NOW - 3_600_000 }),
  live({ session_id: 'd', argv: ['claude'], child_stopped: true, clients: 1, started_unix_ms: NOW - 10_000 }),
];

function ids(list) {
  return list.map((s) => s.session_id);
}

test('key が null ならサーバの返した順のまま (元の配列は変えない)', () => {
  const out = sortSessions(LIST, null, true, NOW);
  assert.deepEqual(ids(out), ['b', 'c', 'a', 'd']);
  assert.notEqual(out, LIST);
});

test('文字列の列は大文字小文字を区別せずに並べ、降順で反転する', () => {
  assert.deepEqual(ids(sortSessions(LIST, 'argv', true, NOW)), ['a', 'd', 'c', 'b']);
  assert.deepEqual(ids(sortSessions(LIST, 'argv', false, NOW)), ['b', 'c', 'd', 'a']);
});

test('uptime は経過の長さ、clients は数値で並べ、値の無い行は先頭 (昇順)', () => {
  assert.deepEqual(ids(sortSessions(LIST, 'uptime', true, NOW)), ['c', 'd', 'b', 'a']);
  assert.deepEqual(ids(sortSessions(LIST, 'clients', true, NOW)), ['c', 'a', 'd', 'b']);
});

test('status は live → stopped → 応答の無いもの の順', () => {
  assert.deepEqual(ids(sortSessions(LIST, 'status', true, NOW)), ['b', 'a', 'd', 'c']);
});

test('絞り込みと並べ替えを重ねても、該当行だけが並べ替え順に残る', () => {
  const shown = sortSessions(LIST, 'session_id', false, NOW).filter((s) => matches(s, 'live'));
  assert.deepEqual(ids(shown), ['b', 'a']);
});

test('知らない key はサーバの返した順のまま', () => {
  assert.deepEqual(ids(sortSessions(LIST, 'nope', true, NOW)), ['b', 'c', 'a', 'd']);
});

// ---- 一致範囲 (ハイライト) ----

function ranges(text, query) {
  return matchRanges(text, parseQuery(query));
}

// 範囲を元の文字列で切り出す (どこが塗られるかを読める形で比べる)。
function slices(text, query) {
  return ranges(text, query).map(([s, e]) => text.slice(s, e));
}

test('語ごとに全ての出現を返し、先頭から順に並べる', () => {
  assert.deepEqual(ranges('claude --resume claude', 'claude'), [[0, 6], [16, 22]]);
  assert.deepEqual(slices('vim -u NONE README.md', 'readme none'), ['NONE', 'README']);
});

test('大文字小文字を区別せず、元の文字列の大文字のまま範囲を返す', () => {
  assert.deepEqual(slices('/Users/Me/Work', 'USERS me'), ['Users', 'Me']);
});

test('重なる・接する範囲はまとめる', () => {
  assert.deepEqual(ranges('abcdef', 'abc cde'), [[0, 5]]);
  assert.deepEqual(ranges('abcdef', 'ab cd'), [[0, 4]]);
  // 同じ語の重なる出現 ("aa" は "aaa" の 0 と 1 に出る)
  assert.deepEqual(ranges('aaa', 'aa'), [[0, 3]]);
});

test('語が無い・空文字列のセルは範囲なし', () => {
  assert.deepEqual(ranges('claude', ''), []);
  assert.deepEqual(ranges('claude', '   '), []);
  assert.deepEqual(ranges('', 'claude'), []);
});

test('語の 1 つでも当たれば、そのセルの範囲を返す (行の該当は全ての語で決まる)', () => {
  const s = live();
  const cells = displayCells(s, NOW);
  const terms = parseQuery('claude プロジェクト');
  assert.equal(matchesTerms(cells, terms), true);
  assert.deepEqual(slices(cells.argv, 'claude プロジェクト'), ['claude']);
  assert.deepEqual(slices(cells.cwd, 'claude プロジェクト'), ['プロジェクト']);
});

test('長いセルの末尾 (画面では隠れた位置) の一致も範囲になる', () => {
  const text = 'claude --model x --append-system-prompt ' + 'long '.repeat(30) + 'tail-word';
  const r = ranges(text, 'TAIL');
  assert.deepEqual(r, [[text.length - 9, text.length - 5]]);
});

test('小文字にすると長さが変わる文字でも、元の文字列の位置で返す', () => {
  // İ (U+0130) は小文字で 2 単位 (i + U+0307) になる
  assert.equal(foldCase('İ').folded.length, 2);
  assert.deepEqual(slices('İstanbul', 'stan'), ['stan']);
  assert.deepEqual(slices('xİstanbul', 'i'), ['İ']);
  // サロゲートペア (絵文字) をまたいでも位置がずれない
  assert.deepEqual(slices('🐙 cwd/ABC', 'abc'), ['ABC']);
});

test('照合と一致範囲は同じ畳み込みを使い、結果が食い違わない', () => {
  const samples = ['ΟΔΟΣ', 'İstanbul', 'Straße', '/Users/Me/プロジェクト', 'claude --RESUME', '🐙 Octo'];
  const queries = ['οδοσ', 'σ', 'ς', 'i', 'İ', 'STRASSE', 'straße', 'me/プロ', 'resume', 'octo', 'ΟΔΟΣ'];
  for (const text of samples) {
    for (const query of queries) {
      const terms = parseQuery(query);
      const cells = Object.fromEntries(COLUMNS.map((k) => [k, '']));
      cells.argv = text;
      const hit = matchesTerms(cells, terms);
      const found = matchRanges(text, terms).length > 0;
      assert.equal(found, hit, `${text} / ${query}`);
    }
  }
});

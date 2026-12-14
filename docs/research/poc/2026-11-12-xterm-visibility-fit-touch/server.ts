// stub gateway: リポの crates/hyoui-web/assets をそのまま配り、auth.js だけ差し替え、
// /api/sessions/<id>/* と WS attach を自前で返す。WS の向こうは pty_helper.py が起こした
// 本物の PTY。手元で常駐している gateway / service と ~/.config/hyoui には一切触れない。
//
// usage: bun server.ts <port>
//
// debug API (計測スクリプト用):
//   POST /debug/spawn    {id, cmd: string[], cols, rows, leader?: boolean, notify?: boolean}
//                        notify=false で旧 daemon (cap resize-notify-v1 無し、resize.info を送らない) を模す
//   POST /debug/resize/<id> {cols, rows}  端末側の leader (CLI の attach) が寸法を変えたことを模す
//   POST /debug/drop/<id>   WS を切る (iOS が背面で WS を切ったことを模す)
//   POST /debug/block/<id>  {block: boolean}  WS の upgrade を断る (再接続を backoff に入れる)
//   GET  /debug/conns/<id>  {opens}  WS の open 回数
//   GET  /debug/log/<id> {input: [{t, hex, text}], resizes: [...], screens: n}
//   POST /debug/clear/<id>
//   POST /debug/type/<id> body = 子へ送る bytes (text)
//
// session.js の差し替え: ページ URL に `poc_variant=<name>` を付けると、Referer を見て
// variants.ts の同名パッチを当てた session.js を返す (リポのファイルは書き換えない)。
import { join } from "node:path";

const HERE = import.meta.dir;
const REPO = join(HERE, "../../../..");
const ASSETS = join(REPO, "crates/hyoui-web/assets");
const port = Number(process.argv[2] ?? 47811);

type Client = { ws: import("bun").ServerWebSocket<WsData> };
type WsData = { id: string };
type Session = {
  id: string;
  proc: ReturnType<typeof Bun.spawn>;
  cols: number;
  rows: number;
  leader: boolean;
  notify: boolean;
  blocked: boolean;
  opens: number;
  log: Uint8Array[];
  logBytes: number;
  input: { t: number; hex: string; text: string }[];
  resizes: { t: number; cols: number; rows: number; via: string; ok: boolean }[];
  screens: number;
  clients: Set<import("bun").ServerWebSocket<WsData>>;
};
const sessions = new Map<string, Session>();
const t0 = Date.now();

function frame(kind: number, body: Uint8Array): Uint8Array {
  const out = new Uint8Array(5 + body.length);
  out[0] = kind;
  new DataView(out.buffer).setUint32(1, body.length);
  out.set(body, 5);
  return out;
}

function spawn(id: string, cmd: string[], cols: number, rows: number, leader: boolean, notify = true) {
  const old = sessions.get(id);
  if (old) {
    try { old.proc.kill(9); } catch {}
    for (const c of old.clients) try { c.close(1000, "respawn"); } catch {}
  }
  const proc = Bun.spawn(["python3", "-I", join(HERE, "pty_helper.py"), String(cols), String(rows), ...cmd], {
    stdin: "pipe", stdout: "pipe", stderr: "inherit", cwd: process.env.POC_CWD ?? HERE,
  });
  const s: Session = { id, proc, cols, rows, leader, notify, blocked: false, opens: 0, log: [], logBytes: 0, input: [], resizes: [], screens: 0, clients: new Set() };
  sessions.set(id, s);
  (async () => {
    for await (const chunk of proc.stdout as ReadableStream<Uint8Array>) {
      s.log.push(chunk);
      s.logBytes += chunk.length;
      for (const c of s.clients) c.sendBinary(chunk);
    }
  })();
  return s;
}

function writeInput(s: Session, bytes: Uint8Array) {
  s.input.push({ t: Date.now() - t0, hex: Buffer.from(bytes).toString("hex"), text: Buffer.from(bytes).toString("latin1") });
  (s.proc.stdin as import("bun").FileSink).write(frame(0, bytes));
  (s.proc.stdin as import("bun").FileSink).flush();
}

// DR-0044: 寸法が変わったら、cap を持つ全 client (leader 含む) へ resize.info を、
// 変わった後の出力と resize.result より前に送る。
function resizePty(s: Session, cols: number, rows: number, via: string, force = false): boolean {
  const ok = s.leader || force;
  s.resizes.push({ t: Date.now() - t0, cols, rows, via, ok });
  if (!ok) return false;
  const changed = s.cols !== cols || s.rows !== rows;
  s.cols = cols; s.rows = rows;
  if (changed && s.notify) for (const c of s.clients) c.send(JSON.stringify({ kind: "resize.info", cols, rows }));
  (s.proc.stdin as import("bun").FileSink).write(frame(1, new TextEncoder().encode(`${cols},${rows}`)));
  (s.proc.stdin as import("bun").FileSink).flush();
  return true;
}

// 生ログを daemon の screen dump の代わりに返す。再生で xterm が端末問い合わせに
// 答えて子へ余計な入力を流さないよう、問い合わせ系の sequence だけ落とす。
const QUERY_RE = new RegExp([
  "\\x1b\\[[>=]?[0-9]*c", "\\x1b\\[[56]n", "\\x1b\\[\\?6n", "\\x1b\\[\\?u", "\\x1b\\[>[0-9]*q",
  "\\x1b\\[\\??[0-9;]*\\$p", "\\x1b\\[1[468]t", "\\x1b\\][0-9]+;\\?(\\x07|\\x1b\\\\)",
  "\\x1bP\\+q[^\\x1b]*\\x1b\\\\", "\\x1bP\\$q[^\\x1b]*\\x1b\\\\",
].join("|"), "g");
function screenDump(s: Session): string {
  const all = Buffer.concat(s.log).toString("utf8");
  return all.replace(QUERY_RE, "");
}

const STUB_AUTH = `
(() => {
  const { resolve } = window.hyouiContract;
  function createAuth(endpoint) {
    return {
      current() { return 'stub'; },
      async acquire() { return 'stub'; },
      async signIn() {},
      registerFromFragment() { return null; },
      hasInvitation() { return false; },
      onAccess() { return () => {}; },
      fetch(path, init = {}) { return fetch(resolve(endpoint, path), init); },
      wsProtocol(access) { return 'hyoui.token.' + access; },
      overlay: null,
    };
  }
  window.hyouiAuth = { createAuth };
})();
`;

const mime = (p: string) =>
  p.endsWith(".js") || p.endsWith(".mjs") ? "text/javascript" : p.endsWith(".css") ? "text/css"
  : p.endsWith(".html") ? "text/html" : p.endsWith(".svg") ? "image/svg+xml"
  : p.endsWith(".woff2") ? "font/woff2" : p.endsWith(".json") || p.endsWith(".webmanifest") ? "application/json"
  : "application/octet-stream";

async function file(path: string): Promise<Response> {
  const f = Bun.file(path);
  if (!(await f.exists())) return new Response("not found", { status: 404 });
  return new Response(f, { headers: { "content-type": mime(path), "cache-control": "no-store" } });
}

Bun.serve<WsData>({
  port,
  hostname: "127.0.0.1",
  async fetch(req, server) {
    const url = new URL(req.url);
    const p = url.pathname;
    let m: RegExpMatchArray | null;

    if (p === "/debug/spawn" && req.method === "POST") {
      const b = await req.json();
      spawn(b.id, b.cmd, b.cols ?? 80, b.rows ?? 24, b.leader ?? true, b.notify ?? true);
      return Response.json({ ok: true });
    }
    if ((m = p.match(/^\/debug\/log\/([^/]+)$/))) {
      const s = sessions.get(m[1]!);
      if (!s) return new Response("no session", { status: 404 });
      return Response.json({ input: s.input, resizes: s.resizes, screens: s.screens, cols: s.cols, rows: s.rows });
    }
    if ((m = p.match(/^\/debug\/kill\/([^/]+)$/))) {
      const s = sessions.get(m[1]!);
      if (s) { try { s.proc.kill(9); } catch {} for (const c of s.clients) try { c.close(1000, "killed"); } catch {} sessions.delete(m[1]!); }
      return Response.json({ ok: true });
    }
    if ((m = p.match(/^\/debug\/drop\/([^/]+)$/)) && req.method === "POST") {
      const s = sessions.get(m[1]!);
      if (s) for (const c of s.clients) try { c.close(1001, "drop"); } catch {}
      return Response.json({ ok: true });
    }
    if ((m = p.match(/^\/debug\/block\/([^/]+)$/)) && req.method === "POST") {
      const s = sessions.get(m[1]!);
      if (s) s.blocked = !!(await req.json()).block;
      return Response.json({ ok: true });
    }
    if ((m = p.match(/^\/debug\/conns\/([^/]+)$/))) {
      const s = sessions.get(m[1]!);
      return Response.json({ opens: s ? s.opens : -1 });
    }
    if ((m = p.match(/^\/debug\/resize\/([^/]+)$/)) && req.method === "POST") {
      const s = sessions.get(m[1]!);
      if (!s) return new Response("no session", { status: 404 });
      const b = await req.json();
      resizePty(s, b.cols, b.rows, "cli", true);
      return Response.json({ ok: true });
    }
    if ((m = p.match(/^\/debug\/emit\/([^/]+)$/)) && req.method === "POST") {
      // 子の出力として browser へ流す (PTY を経由しない)。端末の mode を外から作る計測用
      const s = sessions.get(m[1]!);
      if (!s) return new Response("no session", { status: 404 });
      const bytes = new Uint8Array(await req.arrayBuffer());
      s.log.push(bytes);
      for (const c of s.clients) c.sendBinary(bytes);
      return Response.json({ ok: true });
    }
    if ((m = p.match(/^\/debug\/clear\/([^/]+)$/))) {
      const s = sessions.get(m[1]!);
      if (s) { s.input = []; s.resizes = []; s.screens = 0; }
      return Response.json({ ok: true });
    }
    if ((m = p.match(/^\/debug\/type\/([^/]+)$/)) && req.method === "POST") {
      const s = sessions.get(m[1]!);
      if (!s) return new Response("no session", { status: 404 });
      (s.proc.stdin as import("bun").FileSink).write(frame(0, new Uint8Array(await req.arrayBuffer())));
      (s.proc.stdin as import("bun").FileSink).flush();
      return Response.json({ ok: true });
    }
    if (p === "/version") return Response.json({ version: "poc", build_id: null, protocol: 1 });
    if ((m = p.match(/^\/sessions\/([^/]+)$/))) return file(join(ASSETS, "session.html"));
    if (p === "/assets/auth.js") return new Response(STUB_AUTH, { headers: { "content-type": "text/javascript" } });
    if (p === "/assets/session.js") {
      const ref = req.headers.get("referer");
      const variant = ref ? new URL(ref).searchParams.get("poc_variant") : null;
      let src = await Bun.file(join(ASSETS, "session.js")).text();
      if (variant) {
        // variants.ts は編集しながら使うので、毎回読み直す (server の再起動を要らなくする)
        const { variants } = await import(`./variants.ts?t=${Date.now()}`);
        for (const name of variant.split(",")) {
          const patch = variants[name];
          if (!patch) return new Response(`unknown variant ${name}`, { status: 500 });
          src = patch(src);
        }
      }
      return new Response(src, { headers: { "content-type": "text/javascript", "cache-control": "no-store" } });
    }
    if (p.startsWith("/assets/")) return file(join(ASSETS, p.slice("/assets/".length)));
    if (p.startsWith("/poc/")) return file(join(HERE, p.slice("/poc/".length)));

    if ((m = p.match(/^\/api\/sessions\/([^/]+)(\/[a-z]+)?$/))) {
      const id = decodeURIComponent(m[1]!);
      const s = sessions.get(id);
      const sub = m[2];
      if (!s) return Response.json({ error: { code: "session-not-found", message: "no" } }, { status: 404 });
      if (!sub) return Response.json({ id, child_pid: s.proc.pid, status: "running", child_stopped: false, clients: s.clients.size });
      if (sub === "/screen") {
        s.screens++;
        return new Response(screenDump(s), { headers: { "content-type": "text/plain; charset=utf-8" } });
      }
      if (sub === "/resize" && req.method === "POST") {
        const b = await req.json();
        return resizePty(s, b.cols, b.rows, "http") ? Response.json({ ok: true })
          : Response.json({ error: { code: "not-leader", message: "not leader" } }, { status: 409 });
      }
      if (sub === "/attach") {
        if (s.blocked) return new Response("blocked", { status: 503 });
        const proto = req.headers.get("sec-websocket-protocol") ?? "";
        const ok = server.upgrade(req, { data: { id }, headers: proto ? { "Sec-WebSocket-Protocol": proto.split(",")[0]!.trim() } : {} });
        return ok ? undefined : new Response("upgrade failed", { status: 400 });
      }
    }
    return new Response("not found", { status: 404 });
  },
  websocket: {
    open(ws) {
      const s = sessions.get(ws.data.id);
      if (!s) { ws.close(1011, "no session"); return; }
      s.clients.add(ws);
      s.opens++;
      const caps = s.notify ? ["leader-request-v1", "resize-notify-v1"] : ["leader-request-v1"];
      ws.send(JSON.stringify({ kind: "hello", protocol: 1, version: "poc", build_id: null, caps, auth_expires_at: null }));
      ws.send(JSON.stringify({ kind: "attach.info", mode: s.leader ? "rw" : "rw-no-leader", leader: s.leader }));
      if (s.notify) ws.send(JSON.stringify({ kind: "resize.info", cols: s.cols, rows: s.rows }));
    },
    message(ws, msg) {
      const s = sessions.get(ws.data.id);
      if (!s) return;
      if (typeof msg === "string") {
        const f = JSON.parse(msg);
        if (f.kind === "resize") {
          const ok = resizePty(s, f.cols, f.rows, "ws");
          ws.send(JSON.stringify(ok ? { kind: "resize.result", requestId: f.requestId, ok: true }
            : { kind: "resize.result", requestId: f.requestId, ok: false, error: { code: "not-leader", message: "not leader" } }));
        } else if (f.kind === "leader.request") {
          ws.send(JSON.stringify({ kind: "leader.result", requestId: f.requestId, ok: false, error: { code: "poc", message: "poc" } }));
        }
        return;
      }
      writeInput(s, new Uint8Array(msg as ArrayBuffer | Uint8Array as ArrayBuffer));
    },
    close(ws) {
      sessions.get(ws.data.id)?.clients.delete(ws);
    },
  },
});
console.log(`stub gateway on http://127.0.0.1:${port}/`);

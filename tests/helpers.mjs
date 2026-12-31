import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { connect } from 'node:net';
import { randomBytes, randomUUID } from 'node:crypto';

export const BIN = process.env.SWITCHBOARD_BIN;
export const REDIS = process.env.TEST_REDIS ?? 'redis://127.0.0.1:6399';
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
export const uuid = randomUUID;

export async function start({ db, port, redis, env = {} }) {
  const url = `http://127.0.0.1:${port}`;
  const e = { ...process.env, REDIS_URL: redis ?? `${REDIS}/${db}`, SWITCHBOARD_BIND: `127.0.0.1:${port}`, ...env };
  let child, log = '';
  const up = async () => {
    child = spawn(BIN, ['serve'], { env: e, stdio: ['ignore', 'pipe', 'pipe'] });
    child.stdout.on('data', (d) => (log += d)); child.stderr.on('data', (d) => (log += d));
    for (let i = 0; i < 100; i++) {
      try { if ((await fetch(`${url}/healthz`)).ok) return; } catch {}
      if (child.exitCode !== null) throw new Error(`server exited: ${log}`);
      await sleep(50);
    }
    throw new Error(`server did not start: ${log}`);
  };
  const down = async () => { if (child.exitCode === null) { child.kill(); await once(child, 'exit'); } };
  await up();
  return { url, up, down, log: () => log, token: newKey };
}

export const newKey = () => `sb_${randomBytes(32).toString('hex')}`;
let rpc = 0;
export const post = (url, token, body, headers = {}) => fetch(url, {
  method: 'POST', body: typeof body === 'string' ? body : JSON.stringify(body),
  headers: { 'content-type': 'application/json', accept: 'application/json, text/event-stream', ...(token && { authorization: `Bearer ${token}` }), ...headers },
});

/** Calls a tool the way a 2026-07-28 client does. */
export async function call(s, token, name, args) {
  const r = await post(`${s.url}/mcp`, token, {
    jsonrpc: '2.0', id: ++rpc, method: 'tools/call',
    params: { name, arguments: args, _meta: { 'io.modelcontextprotocol/protocolVersion': '2026-07-28', 'io.modelcontextprotocol/clientCapabilities': {} } },
  }, { 'mcp-protocol-version': '2026-07-28', 'mcp-method': 'tools/call', 'mcp-name': name });
  const j = await r.json();
  if (!j.result) throw new Error(`HTTP ${r.status} ${JSON.stringify(j)}`);
  return j.result.isError ? { error: j.result.content[0].text } : j.result.structuredContent;
}
export const register = async (s, token, name, more = {}) => (await call(s, token, 'register', { name, ...more })).session;
/** Creates a room and brings the other handles in. */
export async function room(s, owner, name, ...others) {
  const r = await call(s, null, 'create_room', { session: owner, name, topic: 't' }); if (r.error) throw new Error(r.error);
  for (const o of others) { const j = await call(s, null, 'join_room', { session: o, token: r.token }); if (j.error) throw new Error(j.error); }
  return r;
}
export const hook = async (s, token, body) => (await post(`${s.url}/v1/hook`, token, body)).json();
export const ack = async (s, token, session_id, ids) => (await post(`${s.url}/v1/ack`, token, { session_id, ids })).json();

/** Collects wake events from a session's stream. */
export async function listen(s, token, sid, headers = {}) {
  const ac = new AbortController();
  const r = await fetch(`${s.url}/v1/stream?session_id=${sid}`, { headers: { authorization: `Bearer ${token}`, ...headers }, signal: ac.signal });
  const wakes = []; const state = { status: r.status, wakes, ended: false, close: () => ac.abort() };
  (async () => {
    let b = ''; const d = new TextDecoder();
    try { for await (const c of r.body) { b += d.decode(c); let i; while ((i = b.indexOf('\n\n')) >= 0) { const m = /^data: ?(.*)$/m.exec(b.slice(0, i)); if (m) wakes.push(JSON.parse(m[1])); b = b.slice(i + 2); } } } catch {}
    state.ended = true;
  })();
  return state;
}
export const until = async (f, ms = 5000) => { const end = Date.now() + ms; while (Date.now() < end) { if (await f()) return true; await sleep(40); } return false; };

/** Records every command Redis receives for one database, including those inside scripts. */
export async function monitor(db) {
  const u = new URL(REDIS); const c = connect(Number(u.port), u.hostname); await once(c, 'connect'); const seen = []; let b = '';
  c.on('data', (d) => { b += d; const l = b.split('\r\n'); b = l.pop(); for (const x of l) { const m = /^\+[\d.]+ \[(\d+) (\S+)\] "(\w+)"/.exec(x); if (m && Number(m[1]) === db) seen.push({ cmd: m[3].toUpperCase(), script: m[2] === 'lua' }); } });
  c.write('MONITOR\r\n'); await sleep(200);
  return { take: () => { const x = seen.splice(0); return { direct: x.filter((e) => !e.script).length, inside: x.filter((e) => e.script).length, x }; }, close: () => c.destroy() };
}
/** Ten connected sessions in one room: idle for a while, then working, then one message to all. */
export async function workload(s, db, idleMs = 17_000) {
  const key = newKey(), n = 10, sids = Array.from({ length: n }, uuid); const me = [];
  const pre = Array.from({ length: 3 }, uuid); const ghosts = await Promise.all(pre.map((x) => listen(s, key, x))); // Open, but never used.
  for (const sid of sids) { me.push((await hook(s, key, { event: 'UserPromptSubmit', session_id: sid, human: true, label: 'w', folder: 'x' })).session); await hook(s, key, { event: 'Stop', session_id: sid }); }
  const r = await room(s, me[0], 'load', ...me.slice(1)); const ls = await Promise.all(sids.map((x) => listen(s, key, x)));
  const turn = async (sid, human) => { let d = await hook(s, key, { event: 'UserPromptSubmit', session_id: sid, human }); if (d.ack.length) await ack(s, key, sid, d.ack); const seen = Math.max(1, ...d.ack); for (let i = 0; i < 5; i++) await hook(s, key, { event: 'PostToolBatch', session_id: sid, seen }); await hook(s, key, { event: 'Stop', session_id: sid }); return d; };
  for (const x of sids) await turn(x, true); await sleep(500);
  const m = await monitor(db); const out = {}; m.take();
  await sleep(idleMs); out.idle = m.take();
  await Promise.all(sids.map((x) => turn(x, true))); await sleep(300); out.working = m.take();
  const t = Date.now(); const sent = await call(s, null, 'send_message', { session: me[0], room: r.room, body: `hello ${uuid()}` }); if (sent.error) throw new Error(sent.error);
  const woke = await until(() => ls.slice(1).every((l) => l.wakes.length === 1)); out.wake_ms = Date.now() - t; const got = await Promise.all(sids.slice(1).map((x) => turn(x, false))); await sleep(300); out.message = m.take();
  out.woke = woke; out.delivered = got.filter((d) => d.context.includes('hello')).length; ls.forEach((l) => l.close()); ghosts.forEach((l) => l.close()); m.close(); return out;
}

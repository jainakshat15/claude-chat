// Holds one outbound stream to the server and tells Claude Code when a message is
// waiting; that starts a new turn, and the prompt hook then delivers the text.
//
// It runs in one of two ways. As the plugin's monitor it lives as long as the
// session. But Claude Code starts monitors only when a session starts, so a session
// that was already open when the plugin was installed has none. For those, hooks.json
// also runs it with --hook: it steps aside if a listener exists, and otherwise wakes
// Claude by exiting with code 2.
import { cleanUrl, paths, read, write } from './common.mjs';

const dir = process.argv[2];
const p = paths(dir);
const asHook = process.argv[3] === '--hook';
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const settings = () => read(p.session) ?? {};
// Changes after /clear, an in-app resume, or new plugin settings.
const identity = (c) => `${c.sid}|${c.url}|${c.token}|${c.person ?? ''}`;

// Exit with the session, even if Claude Code is killed and cannot stop this process.
process.stdout.on('error', () => process.exit(0));
const owner = Number(process.env.CLAUDE_PID);
if (owner) setInterval(() => {
  try { process.kill(owner, 0); } catch (e) { if (e.code === 'ESRCH') process.exit(0); }
}, 10_000).unref();

let last = '';
// One listener per session. Whoever holds this file refreshes it; the monitor always wins.
const claim = () => write(p.listener, { pid: process.pid, at: Date.now(), last });
const other = () => {
  const o = read(p.listener);
  return o && o.pid !== process.pid && Date.now() - o.at < 15_000 ? o : null;
};
if (asHook) {
  let raw = '';
  for await (const c of process.stdin) raw += c;
  let input = {};
  try { input = JSON.parse(raw); } catch { /* treated as no input */ }
  if (!input.session_id || input.agent_id) process.exit(0);
  await sleep(1500); // Lets the monitor, and the hook that saves the session id, go first.
  if (other()) process.exit(0);
  last = read(p.listener)?.last ?? '';
  claim();
  await sleep(300);
  if (other()) process.exit(0); // Two started together; the last to write stays.
} else claim();
setInterval(() => {
  if (asHook && other()) process.exit(0);
  try { claim(); } catch { /* disk trouble must not stop delivery */ }
}, 5000).unref();

const announce = (data) => {
  const d = JSON.parse(data);
  const n = Number(d.waiting) || 1;
  const clean = (s) => String(s ?? '').replace(/[^\w \-]/g, '').slice(0, 80);
  const line = `Switchboard: ${n} message${n === 1 ? '' : 's'} waiting, first from ${clean(d.from)}${clean(d.place) ? ` ${clean(d.place).trim()}` : ''}. The text is delivered with this notification; if it is not, call check_inbox.`;
  if (!asHook) { console.log(line); return; }
  try { claim(); } catch { /* only means it may be announced again */ }
  // Free the place, so the hook at the end of the coming turn starts a new listener.
  write(p.listener, { pid: 0, at: 0, last });
  process.stderr.write(line, () => process.exit(2));
};

const listen = async (cfg) => {
  const abort = new AbortController();
  let alive = Date.now();
  // The server pings every 15 s. Silence means a dead connection (sleep, Wi-Fi change).
  const watch = setInterval(() => {
    if (Date.now() - alive > 50_000 || identity(settings()) !== identity(cfg)) abort.abort();
  }, 2000);
  try {
    const r = await fetch(`${cleanUrl(cfg.url)}/v1/stream?session_id=${encodeURIComponent(cfg.sid)}`, {
      headers: { authorization: `Bearer ${cfg.token}`, accept: 'text/event-stream', ...(cfg.person && { 'x-switchboard-person': cfg.person }), ...(last && { 'last-event-id': last }) },
      signal: abort.signal,
      redirect: 'error',
    });
    if (!r.ok) { await r.body?.cancel(); return r.status; }
    const dec = new TextDecoder();
    let buf = '';
    for await (const chunk of r.body) {
      alive = Date.now();
      buf += dec.decode(chunk, { stream: true });
      let end;
      while ((end = buf.indexOf('\n\n')) >= 0) {
        const f = {};
        for (const line of buf.slice(0, end).split('\n')) {
          const i = line.indexOf(':');
          if (i > 0) f[line.slice(0, i)] = line.slice(i + 1).trimStart();
        }
        buf = buf.slice(end + 2);
        if (f.event === 'wake') { if (f.id) last = f.id; announce(f.data); }
      }
      if (buf.length > 1e6) throw new Error('oversized event');
    }
    return 200;
  } finally {
    clearInterval(watch);
    abort.abort();
  }
};

let fails = 0;
for (;;) {
  const cfg = settings();
  if (!cfg.url || !cfg.token || !cfg.sid) { await sleep(1000); continue; }
  const started = Date.now();
  let status = 0;
  try { status = await listen(cfg); } catch { /* network error: retry below */ }
  if (identity(settings()) !== identity(cfg)) { last = ''; fails = 0; continue; }
  fails = Date.now() - started > 30_000 ? 0 : fails + 1;
  // A refusal will not fix itself quickly, so retry it slowly.
  const cap = status >= 400 && status < 500 ? 120_000 : 30_000;
  await sleep(Math.min(cap, 1000 * 2 ** Math.min(fails, 9)) * (0.5 + Math.random() / 2));
}

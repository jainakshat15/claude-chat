// Lives as long as the session. Holds one outbound stream to the server and
// prints a line when an urgent message is waiting; Claude Code turns that line
// into a new turn, and the prompt hook then delivers the message itself.
import { cleanUrl, paths, read } from './common.mjs';

const dir = process.argv[2];
const p = paths(dir);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const settings = () => read(p.session) ?? {};
// Changes after /clear, an in-app resume, or new plugin settings.
const identity = (c) => `${c.sid}|${c.url}|${c.token}`;

// Exit with the session, even if Claude Code is killed and cannot stop this process.
process.stdout.on('error', () => process.exit(0));
const owner = Number(process.env.CLAUDE_PID);
if (owner) setInterval(() => {
  try { process.kill(owner, 0); } catch (e) { if (e.code === 'ESRCH') process.exit(0); }
}, 10_000).unref();

let last = '';
const announce = (data) => {
  const d = JSON.parse(data);
  const n = Number(d.urgent) || 1;
  const clean = (s) => String(s ?? '').replace(/[^\w \-]/g, '').slice(0, 80);
  console.log(`Switchboard: ${n} urgent message${n === 1 ? '' : 's'} waiting, first from ${clean(d.from)}${clean(d.place) ? ` ${clean(d.place).trim()}` : ''}. The text is delivered with this notification; if it is not, call check_inbox.`);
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
      headers: { authorization: `Bearer ${cfg.token}`, accept: 'text/event-stream', ...(last && { 'last-event-id': last }) },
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

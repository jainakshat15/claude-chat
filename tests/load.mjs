// Usage: node tests/load.mjs <url>  - 50 live streams plus concurrent sends.
import { newKey, call, listen, register, uuid, sleep } from './helpers.mjs';
const [, , url] = process.argv; const token = newKey(); const s = { url };
const ls = await Promise.all(Array.from({ length: 50 }, () => listen(s, token, uuid())));
const ids = await Promise.all(Array.from({ length: 25 }, (_, i) => register(s, token, `load-${i}`)));
const room = (await call(s, token, 'create_room', { session: ids[0], name: 'load', topic: 't' })); await Promise.all(ids.slice(1).map((x) => call(s, token, 'join_room', { session: x, token: room.token })));
const t = []; await Promise.all(ids.map(async (x) => { for (let i = 0; i < 15; i++) { const a = performance.now(); const r = await call(s, token, 'send_message', { session: x, room: room.room, body: `message ${i}` }); if (!r.id) throw new Error(JSON.stringify(r)); t.push(performance.now() - a); } }));
t.sort((a, b) => a - b); console.log(`streams open: ${ls.filter((l) => !l.ended).length}/50, sends: ${t.length}, p50 ${t[t.length >> 1].toFixed(1)} ms, p99 ${t[Math.floor(t.length * 0.99)].toFixed(1)} ms`);
await sleep(8000); process.exit(0);

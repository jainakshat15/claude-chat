// Redis may be billed per command, so quiet sessions must cost nothing.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { connect } from 'node:net';
import { start, workload, call, register, room, hook, ack, listen, until, uuid, newKey, sleep, REDIS } from './helpers.mjs';
let s; before(async () => { s = await start({ db: 6, port: 18106, env: { MAX_SESSIONS_PER_IP_HOUR: '1000' } }); }); after(() => s.down());
test('idle and working sessions cause no Redis traffic; a message costs a few commands and is still instant', async () => {
  const o = await workload(s, 6);
  assert.deepEqual(o.idle.x, []); assert.deepEqual(o.working.x, []);
  assert.ok(o.woke && o.wake_ms < 1000, `${o.wake_ms}`); assert.equal(o.delivered, 9); assert.ok(o.message.direct <= 45, `${o.message.direct} commands for 9 recipients`);
});
test('no message is missed when sends and checks overlap', async () => {
  const key = newKey(), sid = uuid(); const me = (await hook(s, key, { event: 'UserPromptSubmit', session_id: sid, human: true, label: 'z', folder: 'y' })).session; await hook(s, key, { event: 'Stop', session_id: sid });
  const from = await Promise.all(Array.from({ length: 6 }, (_, i) => register(s, null, `from-${i}`))); await room(s, me, 'race', ...from); const l = await listen(s, key, sid); const seen = new Set(); let busy = true;
  const reader = (async () => { while (busy || seen.size < 60) { const d = await hook(s, key, { event: 'PostToolBatch', session_id: sid }); for (const m of d.context.matchAll(/n-\d-\d+/g)) seen.add(m[0]); if (d.ack.length) await ack(s, key, sid, d.ack); await sleep(3); if (stop) break; } })();
  let stop = false; const errs = []; await Promise.all(from.map(async (f, i) => { for (let k = 0; k < 10; k++) { const r = await call(s, null, 'send_message', { session: f, to: ['z-y'], body: `n-${i}-${k}` }); if (r.error) errs.push(r.error); } }));
  busy = false; await until(() => seen.size === 60, 4000); stop = true; await reader; assert.deepEqual(errs, []); assert.equal(seen.size, 60);
  await hook(s, key, { event: 'Stop', session_id: sid }); await sleep(100); const w = l.wakes.length; await call(s, null, 'send_message', { session: from[0], to: ['z-y'], body: 'last' }); assert.ok(await until(() => l.wakes.length > w, 1500)); l.close();
});
test('a message still gets through after Redis closed the idle connection', async () => {
  const own = await start({ db: 15, port: 18115 }); const a = await register(own, null, 'aa'), b = await register(own, null, 'bb'); const r = await room(own, a, 'idle', b);
  const u = new URL(REDIS), c = connect(Number(u.port), u.hostname); let list = ''; c.on('data', (d) => { list += d; }); c.write('CLIENT LIST\r\n'); await until(() => /db=15 /.test(list));
  for (const id of [...list.matchAll(/id=(\d+) [^\n]*? db=15 /g)].map((m) => m[1])) c.write(`CLIENT KILL ID ${id}\r\n`);
  assert.match(list, /db=15 /); await sleep(10_500); const x = await call(own, null, 'send_message', { session: a, room: r.room, body: 'after the break' }); c.destroy(); own.down(); assert.equal(x.error, undefined);
});

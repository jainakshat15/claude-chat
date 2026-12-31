import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { start, call, register, room, post, hook, listen, until, uuid, sleep, ack } from './helpers.mjs';
let s, A, B;
const env = { MAX_MESSAGES_PER_MINUTE: '1000', MAX_URGENT_PER_HOUR: '2', MAX_UNATTENDED_MESSAGES: '5', MAX_INBOX: '3' };
before(async () => { s = await start({ db: 3, port: 18103, env }); A = s.token('laptop-a'); B = s.token('laptop-b'); });
after(() => s.down());
const plug = async (token, repo) => { const sid = uuid(); const r = await hook(s, token, { event: 'UserPromptSubmit', session_id: sid, human: true, repo, label: token === A ? 'laptop-a' : 'laptop-b' }); await hook(s, token, { event: 'Stop', session_id: sid }); return { sid, me: r.session }; };

test('the loop guard stops unattended chatter until a person types', async () => {
  const x = await plug(A, 'o/loop'); await room(s, x.me, 'pair', await register(s, B, 'peer')); const go = (i) => call(s, A, 'send_message', { session: x.me, to: 'peer', body: `m${i}` });
  for (let i = 0; i < 5; i++) assert.ok((await go(i)).id);
  assert.match((await go(5)).error, /loop guard/);
  await hook(s, A, { event: 'UserPromptSubmit', session_id: x.sid, human: false }); assert.match((await go(6)).error, /loop guard/);
  await hook(s, A, { event: 'UserPromptSubmit', session_id: x.sid, human: true }); assert.ok((await go(7)).id);
});
test('urgent quota refuses clearly and queued still works', async () => {
  const x = await plug(A, 'o/urg'); await room(s, x.me, 'pair', await register(s, B, 'peer2')); const go = (b, priority) => call(s, A, 'send_message', { session: x.me, to: 'peer2', body: b, priority });
  await go('1', 'urgent'); await go('2', 'urgent'); assert.match((await go('3', 'urgent')).error, /urgent limit/); assert.ok((await go('3', 'queued')).id);
});
test('a full inbox drops the oldest and says so', async () => {
  const x = await plug(A, 'o/full'); const y = await plug(B, 'o/full'); await room(s, x.me, 'pair', y.me);
  for (let i = 0; i < 5; i++) await call(s, A, 'send_message', { session: x.me, to: 'laptop-b-full', body: `n${i}` });
  const c = (await hook(s, B, { event: 'UserPromptSubmit', session_id: y.sid })).context; assert.ok(!c.includes('n1') && c.includes('n2') && c.includes('n4')); assert.match(c, /2 older messages/);
});
test('a server restart loses nothing and streams resume', async () => {
  const x = await plug(A, 'o/re'); const y = await plug(B, 'o/re'); await room(s, x.me, 'pair', y.me); const l = await listen(s, B, y.sid);
  await call(s, A, 'send_message', { session: x.me, to: 'laptop-b-re', body: 'before restart', priority: 'urgent' }); assert.ok(await until(() => l.wakes.length === 1));
  await s.down(); assert.ok(await until(() => l.ended)); await s.up();
  const l2 = await listen(s, B, y.sid); assert.ok(await until(() => l2.wakes.length === 1), 'still pending, so announced again');
  assert.match((await hook(s, B, { event: 'UserPromptSubmit', session_id: y.sid })).context, /before restart/); l2.close();
});
test('fifty live streams stay open together', async () => {
  const ls = await Promise.all(Array.from({ length: 50 }, () => listen(s, A, uuid()))); await sleep(500); assert.ok(ls.every((l) => l.status === 200 && !l.ended)); ls.forEach((l) => l.close());
});
test('a Redis outage gives clear errors, then recovers with data intact', { skip: !process.env.TEST_REDIS_CONTAINER }, async () => {
  const c = process.env.TEST_REDIS_CONTAINER; const d = (...a) => spawnSync('docker', [...a, c]);
  const o = await start({ port: 18113, redis: process.env.TEST_REDIS2 });
  try {
    const T = o.token(); const p = await register(o, T, 'pp'); await room(o, p, 'pair', await register(o, T, 'qq')); await call(o, T, 'send_message', { session: p, to: 'qq', body: 'durable' });
    d('kill'); await sleep(300);
    const t = Date.now(); const h = await fetch(`${o.url}/healthz`); assert.equal(h.status, 503); assert.ok(Date.now() - t < 4000);
    const r = await fetch(`${o.url}/v1/hook`, { method: 'POST', headers: { authorization: `Bearer ${T}`, 'content-type': 'application/json' }, body: JSON.stringify({ event: 'Stop', session_id: uuid() }) }); assert.equal(r.status, 503);
    d('start'); assert.ok(await until(async () => (await fetch(`${o.url}/healthz`)).ok, 15_000), 'recovers');
    assert.equal((await call(o, T, 'read_messages', { session: p, with: 'qq' })).messages[0].body, 'durable');
  } finally { await o.down(); }
});
test('one network cannot flood the server with rooms, sessions or streams', async () => {
  const from = (ip) => ({ 'x-forwarded-for': `9.9.9.9, ${ip}` }); const key = s.token();
  const mk = async (ip) => (await post(`${s.url}/v1/hook`, key, { event: 'UserPromptSubmit', session_id: uuid(), folder: 'f' }, from(ip))).status;
  let ok = 0; for (let i = 0; i < 62; i++) if ((await mk('1.1.1.1')) === 200) ok++; assert.equal(ok, 60); assert.equal(await mk('2.2.2.2'), 200, 'others are unaffected');
  const x = await plug(A, 'o/flood'); let made = 0, err; for (let i = 0; i < 25; i++) { const r = await call(s, A, 'create_room', { session: x.me, name: 'flood', topic: 't' }); if (r.room) made++; else err = r.error; } assert.ok(made <= 20); assert.match(err, /too many new rooms/);
  const ls = await Promise.all(Array.from({ length: 101 }, () => listen(s, key, uuid(), from('3.3.3.3')))); assert.equal(ls.filter((l) => l.status === 200).length <= 100, true); assert.ok(ls.some((l) => l.status === 429)); ls.forEach((l) => l.close());
});

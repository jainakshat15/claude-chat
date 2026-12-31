import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { start, call as raw, register as reg, room, post, uuid, hook, newKey } from './helpers.mjs';
let s, a, b, R; const call = (name, args) => raw(s, null, name, args); const register = (name, more) => reg(s, null, name, more);
before(async () => { s = await start({ db: 1, port: 18101, env: { MAX_ROOMS_PER_IP_HOUR: '1000' } }); a = await register('alice', { repo: 'o/r' }); b = await register('bob', { repo: 'o/r' }); R = await room(s, a, 'base', b); });
after(() => s.down());

test('serves both the old handshake and the current protocol, with no sign-up', async () => {
  const init = await post(`${s.url}/mcp`, null, { jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-11-25', capabilities: {}, clientInfo: { name: 't', version: '1' } } });
  assert.equal(init.status, 200); assert.equal((await init.json()).result.serverInfo.name, 'switchboard');
  const list = await (await post(`${s.url}/mcp`, null, { jsonrpc: '2.0', id: 2, method: 'tools/list' }, { 'mcp-protocol-version': '2025-11-25' })).json();
  assert.equal(list.result.tools.length, 26);
  assert.equal((await post(`${s.url}/mcp`, null, { jsonrpc: '2.0', method: 'notifications/initialized' })).status, 202);
  assert.equal((await fetch(`${s.url}/mcp`, { headers: { accept: 'text/event-stream' } })).status, 405);
});
test('rejects browser origins, malformed and oversized bodies, and bad install keys', async () => {
  assert.equal((await post(`${s.url}/mcp`, null, { jsonrpc: '2.0', id: 1, method: 'tools/list' }, { origin: 'https://evil.example' })).status, 403);
  const bad = (await post(`${s.url}/mcp`, null, '{nope')).status; assert.ok(bad >= 400 && bad < 500, `${bad}`);
  assert.equal((await post(`${s.url}/mcp`, null, 'x'.repeat(300_000))).status, 413);
  for (const k of [null, 'sb_short', 'x'.repeat(67)]) assert.equal((await post(`${s.url}/v1/hook`, k, {})).status, 401);
  assert.equal((await post(`${s.url}/v1/hook`, newKey(), { event: 'Stop', session_id: '../../etc' })).status, 400);
});
test('strangers see nothing: no sessions, no rooms, no messages', async () => {
  const x = await register('stranger'); const { sessions } = await call('list_sessions', { session: x });
  assert.deepEqual(sessions.map((c) => c.name), ['stranger']); assert.deepEqual((await call('list_rooms', { session: x })).rooms, []);
  assert.match((await call('send_message', { session: x, to: 'alice', body: 'hi' })).error, /shares a room/);
  assert.match((await call('send_message', { session: x, room: R.room, body: 'hi' })).error, /not in a room/);
  for (const t of ['read_messages', 'room_token', 'update_room']) assert.match((await call(t, { session: x, room: R.room, ...(t === 'update_room' && { paused: true }) })).error, /not in a room/);
  assert.match((await call('list_rooms', { session: 'a_' + '0'.repeat(32) })).error, /unknown session handle/);
});
test('a session id from another install does not give access', async () => {
  const sid = uuid(), k1 = newKey(); const r1 = await hook(s, k1, { event: 'UserPromptSubmit', session_id: sid, folder: 'p' });
  const r2 = await hook(s, newKey(), { event: 'UserPromptSubmit', session_id: sid, folder: 'p' }); assert.notEqual(r1.session, r2.session);
});
test('a room token is the way in, and wrong ones all look the same', async () => {
  const r = await call('create_room', { session: a, name: '#Auth Work!', topic: 'login' }); assert.match(r.room, /^auth-work-[0-9a-f]{4}$/); assert.ok(r.share.includes(r.token));
  const again = await call('create_room', { session: b, name: 'auth work', topic: 'x' }); assert.notEqual(again.room, r.room);
  await call('send_message', { session: a, room: r.room, body: 'before' }); await call('update_room', { session: a, room: r.room, notes: 'Use JWT' });
  const x = await register('carol'); const no = async (t) => (await call('join_room', { session: x, token: t })).error;
  assert.match(await no('hello'), /not a room token/); const wrong = await no(`swb_${'0'.repeat(32)}_${r.room}`); assert.match(wrong, /not valid/); assert.equal(await no(`swb_${'0'.repeat(32)}_nope-1234`), wrong);
  const j = await call('join_room', { session: x, token: ` ${r.token}\n` }); assert.ok(j.newly_joined); assert.deepEqual(j.context.map((c) => [c.name, c.text]), [['notes', 'Use JWT']]); assert.equal(j.recent[0].body, 'before'); assert.equal(j.members.length, 2);
  assert.ok(!(await call('join_room', { session: x, token: r.token })).newly_joined);
  assert.equal((await call('send_message', { session: x, to: 'alice', body: 'now reachable' })).recipients[0].name, 'alice');
});
test('the creator can replace the token and remove people; others cannot', async () => {
  const r = await room(s, a, 'mgmt', b); assert.equal((await call('room_token', { session: b, room: r.room })).token, r.token);
  assert.match((await call('room_token', { session: b, room: r.room, replace: true })).error, /only the session that created/);
  const t2 = (await call('room_token', { session: a, room: r.room, replace: true })).token; const x = await register('dave');
  assert.match((await call('join_room', { session: x, token: r.token })).error, /not valid/); assert.ok((await call('join_room', { session: x, token: t2 })).newly_joined);
  const out = await call('room_token', { session: a, room: r.room, remove: 'dave' }); assert.equal(out.removed, 'dave');
  assert.match((await call('join_room', { session: x, token: t2 })).error, /not valid/); assert.match((await call('read_messages', { session: x, room: r.room })).error, /not in a room/);
  assert.ok((await call('list_rooms', { session: b })).rooms.some((q) => q.room === r.room));
});
test('the invitation names the server people actually use', async () => {
  const r = await call('room_token', { session: a, room: R.room }); assert.ok(r.share.includes(`--config server_url=${s.url}\n`), r.share);
  assert.equal((await post(`${s.url}//mcp`, null, { jsonrpc: '2.0', id: 1, method: 'tools/list' }, { 'mcp-protocol-version': '2025-11-25' })).status, 200);
});
test('pause and leave', async () => {
  const r = await room(s, a, 'life', b); await call('update_room', { session: b, room: r.room, paused: true });
  assert.match((await call('send_message', { session: a, room: r.room, body: 'x' })).error, /paused/); await call('update_room', { session: b, room: r.room, paused: false });
  assert.equal((await call('send_message', { session: a, room: r.room, body: 'after' })).recipients[0].name, 'bob');
  assert.ok((await call('leave_room', { session: b, room: r.room })).left); assert.match((await call('send_message', { session: b, room: r.room, body: 'x' })).error, /not in a room/);
});
test('names are unique, renamable and freed', async () => {
  const x = await call('register', { name: 'Alice' }); assert.equal(x.name, 'alice-2'); assert.match((await call('set_status', { session: x.session, name: 'bob' })).error, /taken/);
  assert.equal((await call('set_status', { session: x.session, name: 'zed' })).name, 'zed'); assert.equal((await call('register', { name: 'alice-2' })).name, 'alice-2');
  assert.deepEqual(await call('rename_session', { session: x.session, name: 'Sam API' }), { name: 'sam-api', previous: 'zed' }); assert.match((await call('rename_session', { session: x.session, name: 'bob' })).error, /taken/);
});
test('direct messages are private to the two sessions and page correctly', async () => {
  const e = await register('eve'); await call('join_room', { session: e, token: R.token });
  for (let i = 1; i <= 5; i++) await call('send_message', { session: a, to: 'bob', body: `dm ${i}` });
  const p1 = await call('read_messages', { session: b, with: 'alice', limit: 2 }); assert.deepEqual(p1.messages.map((m) => m.body), ['dm 4', 'dm 5']);
  const p2 = await call('read_messages', { session: b, with: 'alice', limit: 2, before: p1.messages[0].id }); assert.deepEqual(p2.messages.map((m) => m.body), ['dm 2', 'dm 3']);
  assert.equal((await call('read_messages', { session: e, with: 'alice' })).messages.length, 0);
});
test('overlapping files are reported', async () => {
  await call('set_status', { session: a, files: ['./src/auth/'], working_on: 'auth' }); assert.equal((await call('set_status', { session: b, files: ['src\\auth\\login.rs'] })).overlap[0].session, 'alice');
});
test('bad input gets a clear error, not a crash', async () => {
  for (const [args, re] of [
    [{ body: '', to: 'alice' }, /empty/], [{ body: 'x' }, /set `room`/], [{ body: 'x', to: ['alice'], room: 'r' }, /not in a room/], [{ body: 'x', to: 'nobody' }, /Reachable now: .*alice/], [{ body: 'x', to: 'bob' }, /own name/],
    [{ body: 'x'.repeat(7000), to: 'alice' }, /limit is 6000/], [{ body: 'k ghp_' + 'a1'.repeat(18), to: 'alice' }, /secret/],
    [{ body: `join ${R.token}`, to: 'alice' }, /secret/], [{ body: `my handle ${b}`, to: 'alice' }, /secret/], [{ body: 'x', to: 'alice', bogus: 1 }, /unknown field/],
  ]) assert.match((await call('send_message', { session: b, ...args })).error, re);
  await assert.rejects(call('nope', {}), /unknown tool/);
  const t = '日本語 😀 "quotes" \\ back\nline'; await call('send_message', { session: a, to: 'bob', body: t }); assert.equal((await call('read_messages', { session: b, with: 'alice', limit: 1 })).messages[0].body, t);
});

// The dashboard and personal keys: who gets in, what is shown, and that nothing leaks.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { start, call, register, room, hook, listen, ack, until, uuid, newKey, post, sleep, monitor } from './helpers.mjs';

const PASS = 'correct horse battery';
let s, cookie;
const web = (path, body, headers = {}) => fetch(`${s.url}/admin${path}`, { headers: { cookie, ...(body && { 'content-type': 'application/json', 'x-switchboard-admin': '1' }), ...headers }, ...(body && { method: 'POST', body: JSON.stringify(body) }) });
const act = async (body) => { const r = await web('/api/action', body); return r.json(); };
const state = async () => (await web('/api/state')).json();
const login = async (srv, password, ip = '9.9.9.1') => post(`${srv.url}/admin/api/login`, null, { user: 'admin', password }, { 'x-switchboard-admin': '1', 'x-forwarded-for': ip });
async function feed() {
  const ac = new AbortController(); const r = await fetch(`${s.url}/admin/api/events`, { headers: { cookie }, signal: ac.signal }); const seen = []; let raw = '';
  (async () => { const d = new TextDecoder(); let b = ''; try { for await (const c of r.body) { b += d.decode(c); let i; while ((i = b.indexOf('\n\n')) >= 0) { const m = /^data: ?(.*)$/m.exec(b.slice(0, i)); if (m) { raw += m[1]; seen.push(JSON.parse(m[1])); } b = b.slice(i + 2); } } } catch {} seen.ended = true; })();
  await sleep(150); return { seen, raw: () => raw, close: () => ac.abort() };
}
before(async () => {
  s = await start({ db: 7, port: 18107, env: { ADMIN_PASSWORD: PASS, MAX_SESSIONS_PER_IP_HOUR: '1000', MAX_ROOMS_PER_IP_HOUR: '1000', MAX_JOINS_PER_IP_HOUR: '1000' } });
  const r = await login(s, PASS); assert.equal(r.status, 200); const c = r.headers.get('set-cookie'); assert.match(c, /HttpOnly; SameSite=Strict/); cookie = c.split(';')[0];
});
after(() => s.down());

test('off without a password; short passwords and invite-only without a dashboard are refused at start', async () => {
  const off = await start({ db: 8, port: 18108 }); assert.equal((await fetch(`${off.url}/admin`)).status, 404); assert.equal((await fetch(`${off.url}/admin/api/state`)).status, 404); await off.down();
  await assert.rejects(start({ db: 8, port: 18108, env: { ADMIN_PASSWORD: 'short' } }), /at least 12/); await assert.rejects(start({ db: 8, port: 18108, env: { INVITE_ONLY: 'true' } }), /needs ADMIN_PASSWORD/);
});

test('every data path needs a sign-in; writes need the header; guesses are limited', async () => {
  for (const p of ['state', 'room?name=x', 'direct?session=x', 'events']) assert.equal((await fetch(`${s.url}/admin/api/${p}`)).status, 401, p);
  assert.equal((await fetch(`${s.url}/admin/api/state`, { headers: { cookie: 'switchboard_admin=' } })).status, 401);
  assert.equal((await post(`${s.url}/admin/api/action`, null, { do: 'delete_room', room: 'x' }, { 'x-switchboard-admin': '1' })).status, 401);
  assert.equal((await fetch(`${s.url}/admin/api/action`, { method: 'POST', headers: { cookie, 'content-type': 'application/json' }, body: '{"do":"delete_room","room":"x"}' })).status, 403);
  const tries = []; for (let i = 0; i < 10; i++) tries.push((await login(s, 'wrong password', '9.9.9.2')).status);
  assert.deepEqual(tries, [...Array(8).fill(401), 429, 429]); assert.equal((await login(s, PASS, '9.9.9.2')).status, 429); assert.equal((await login(s, PASS, '9.9.9.3')).status, 200);
  const page = await fetch(`${s.url}/admin`); assert.equal(page.status, 200); assert.match(page.headers.get('content-security-policy'), /default-src 'none'/); assert.equal(page.headers.get('x-frame-options'), 'DENY');
});

test('shows sessions, rooms and live messages without ever revealing a handle or room token', async () => {
  const key = newKey(), sid = uuid(), a = (await hook(s, key, { event: 'UserPromptSubmit', session_id: sid, human: true, label: 'ana', folder: 'web' })).session; await hook(s, key, { event: 'Stop', session_id: sid });
  const b = await register(s, null, 'bob'), c = await register(s, null, 'cyd'); const r = await room(s, b, 'plans', a, c); const l = await listen(s, key, sid); const f = await feed();
  assert.ok(await until(async () => (await state()).sessions.find((x) => x.name === 'ana-web')?.presence === 'idle'));
  await call(s, null, 'send_message', { session: b, room: r.room, body: 'to all <b>hi</b>' }); await call(s, null, 'send_message', { session: b, to: 'cyd', body: 'only you' });
  await call(s, null, 'write_context', { session: b, room: r.room, name: 'api', text: 'v1' }); await call(s, null, 'add_todos', { session: b, room: r.room, todos: [{ title: 'ship', assign: ['ana-web'] }] });
  assert.ok(await until(() => f.seen.some((e) => e.t === 'board') && f.seen.filter((e) => e.t === 'message').length >= 3));
  const all = f.seen.find((e) => e.body?.includes('to all')); assert.equal(all.to_ids.length, 2); assert.equal(f.seen.find((e) => e.body === 'only you').to_ids.length, 1);
  const d = await hook(s, key, { event: 'UserPromptSubmit', session_id: sid }); await ack(s, key, sid, d.ack); assert.ok(await until(() => f.seen.some((e) => e.t === 'read' && e.ids.includes(all.id))));
  l.close(); assert.ok(await until(() => f.seen.some((e) => e.t === 'presence' && Object.values(e.set).includes('off'))));
  const st = await state(), rm = await (await web(`/api/room?name=${r.room}`)).json(), cy = st.sessions.find((x) => x.name === 'cyd'), dm = await (await web(`/api/direct?session=${cy.id}`)).json();
  assert.equal(rm.context[0].text, 'v1'); assert.deepEqual(rm.todos[0].assigned, ['ana-web']); assert.equal(dm.messages.at(-1).body, 'only you'); assert.ok(st.recent.some((m) => m.body.includes('to all')));
  const everything = JSON.stringify([st, rm, dm]) + f.raw(); for (const secret of [a, b, c, r.token, r.token.slice(4, 36), key]) assert.ok(!everything.includes(secret)); assert.ok(!/a_[0-9a-f]{32}/.test(everything)); f.close();
});

test('room and session actions work and take effect at once', async () => {
  const a = await register(s, null, 'dan'), b = await register(s, null, 'eve'); const r = await room(s, a, 'acts', b); const id = async (n) => (await state()).sessions.find((x) => x.name === n)?.id;
  assert.equal((await act({ do: 'show_token', room: r.room })).token, r.token);
  await act({ do: 'pause_room', room: r.room, on: true }); assert.match((await call(s, null, 'send_message', { session: a, room: r.room, body: 'x1' })).error, /paused/); await act({ do: 'pause_room', room: r.room, on: false });
  await act({ do: 'remove_member', room: r.room, session: await id('eve') }); assert.match((await call(s, null, 'join_room', { session: b, token: r.token })).error, /not valid/);
  const t = (await act({ do: 'replace_token', room: r.room })).token; assert.ok(!(await call(s, null, 'join_room', { session: b, token: t })).error);
  await act({ do: 'delete_session', session: await id('eve') }); assert.match((await call(s, null, 'list_rooms', { session: b })).error, /unknown session/); assert.equal(await id('eve'), undefined);
  await act({ do: 'delete_room', room: r.room }); assert.deepEqual((await call(s, null, 'list_rooms', { session: a })).rooms, []); assert.match((await act({ do: 'show_token', room: r.room })).error, /no longer exists/);
});

test('personal keys name a person; blocking cuts every session off at once and survives a restart', async () => {
  const { key: pk } = await act({ do: 'add_person', name: 'Fay' }); assert.match(pk, /^sbk_[0-9a-f]{64}$/); assert.match((await act({ do: 'add_person', name: 'fay' })).error, /already/);
  const k = newKey(), sid = uuid(), H = { 'x-switchboard-person': pk }; const h = (key, headers, ev = 'UserPromptSubmit') => post(`${s.url}/v1/hook`, key, { event: ev, session_id: sid, human: true, label: 'fay', folder: 'p' }, headers);
  const me = (await (await h(k, H)).json()).session; let st = await state(); const p = st.people.find((x) => x.name === 'fay'); assert.equal(st.sessions.find((x) => x.name === 'fay-p').person, 'fay'); assert.ok(!JSON.stringify(st).includes(pk));
  assert.equal((await h(newKey(), { 'x-switchboard-person': `sbk_${'0'.repeat(64)}` })).status, 403);
  const l = await listen(s, k, sid, H); await sleep(100); await act({ do: 'block_person', person: p.id, on: true });
  assert.ok(await until(() => l.ended, 3000), 'the stream ends'); const r = await h(k, H); assert.equal(r.status, 403); assert.match((await r.json()).error, /blocked/); assert.match((await call(s, null, 'list_rooms', { session: me })).error, /blocked/);
  await s.down(); await s.up(); const again = await login(s, PASS); cookie = again.headers.get('set-cookie').split(';')[0]; assert.equal((await h(k, H)).status, 403);
  await act({ do: 'block_person', person: p.id, on: false }); assert.equal((await h(k, H)).status, 200);
  const fresh = (await act({ do: 'new_key', person: p.id })).key; assert.equal((await h(k, H)).status, 403); assert.equal((await h(k, { 'x-switchboard-person': fresh })).status, 200);
  st = await state(); const install = st.sessions.find((x) => x.name === 'fay-p').install; await act({ do: 'block_install', install, on: true }); assert.equal((await h(k, { 'x-switchboard-person': fresh })).status, 403); assert.match((await act({ do: 'block_install', install: 'mcp', on: true })).error, /plugin/); await act({ do: 'block_install', install, on: false });
});

test('invite-only admits keys only; hidden text stays hidden', async () => {
  const x = await start({ db: 9, port: 18109, env: { ADMIN_PASSWORD: PASS, ADMIN_SEES_MESSAGES: 'false' } }); const c = (await login(x, PASS)).headers.get('set-cookie').split(';')[0];
  const a = await register(x, null, 'gus'); const r = await room(x, a, 'quiet'); await call(x, null, 'send_message', { session: a, room: r.room, body: 'private words' }); await call(x, null, 'write_context', { session: a, room: r.room, name: 'n1', text: 'private words' }); await call(x, null, 'add_todos', { session: a, room: r.room, todos: [{ title: 'private words' }] });
  const get = async (p) => (await fetch(`${x.url}/admin/api/${p}`, { headers: { cookie: c } })).text(); const seen = await get('state') + await get(`room?name=${r.room}`); assert.ok(seen.includes(r.room) && !seen.includes('private words')); assert.equal(r.privacy, undefined);
  const key = (await (await post(`${x.url}/admin/api/action`, null, { do: 'add_person', name: 'hal' }, { cookie: c, 'x-switchboard-admin': '1' })).json()).key; await x.down();
  const y = await start({ db: 9, port: 18109, env: { ADMIN_PASSWORD: PASS, INVITE_ONLY: 'true' } }); const h = (headers) => post(`${y.url}/v1/hook`, newKey(), { event: 'UserPromptSubmit', session_id: uuid(), human: true, label: 'hal', folder: 'q' }, headers);
  const no = await h({}); assert.equal(no.status, 403); assert.match((await no.json()).error, /invite-only/); assert.equal((await h({ 'x-switchboard-person': key })).status, 200); assert.match((await call(y, null, 'register', { name: 'ivy' })).error, /invite-only/); assert.match((await call(y, null, 'list_rooms', { session: a })).error, /invite-only/); await y.down();
});

test('an open dashboard adds no Redis traffic', async () => {
  await state(); const f = await feed(); await sleep(300); const m = await monitor(7); m.take(); await sleep(6000); assert.deepEqual(m.take().x, []); m.close(); f.close();
});

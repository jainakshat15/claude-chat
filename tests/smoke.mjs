// Usage: node tests/smoke.mjs <url>  - checks a deployed server end to end.
import assert from 'node:assert/strict';
import { newKey, call, hook, ack, listen, until, uuid } from './helpers.mjs';
const [, , url] = process.argv; const token = newKey(); const s = { url }, sid = uuid();
const a = (await call(s, token, 'register', { name: 'smoke-a' }));
const b = await hook(s, token, { event: 'UserPromptSubmit', session_id: sid, human: true, folder: 'smoke' }); await hook(s, token, { event: 'Stop', session_id: sid });
const name = /session is "([^"]+)"/.exec(b.context)[1]; const l = await listen(s, token, sid);
const r = await call(s, token, 'create_room', { session: a.session, name: 'smoke', topic: 'smoke test' }); const room = r.room; await call(s, token, 'join_room', { session: b.session, token: r.token });
const t = Date.now(); await call(s, token, 'send_message', { session: a.session, room, body: 'hello' });
assert.ok(await until(() => l.wakes.length === 1)); const ms = Date.now() - t;
const d = await hook(s, token, { event: 'UserPromptSubmit', session_id: sid }); assert.match(d.context, /hello/); assert.equal((await ack(s, token, sid, d.ack)).acknowledged, 1);
const as = (who) => async (tool, args = {}) => { const v = await call(s, token, tool, { session: who, room, ...args }); assert.ok(!v.error, `${tool}: ${v.error}`); return v; }; const A = as(a.session), B = as(b.session);
await A('write_context', { name: 'api', text: 'v1' }); await B('write_context', { name: 'api', text: 'v2', mode: 'append' }); assert.equal((await A('read_context', { name: 'api' })).text, 'v1\nv2');
await Promise.all([A, B, A, B].map((x, i) => x('write_scratchpad', { text: `n${i}`, mode: 'append' }))); assert.equal((await A('read_scratchpad', { name: 'main' })).version, 4);
const [t1, t2] = (await A('add_todos', { todos: [{ title: 'one' }, { title: 'two' }] })).added.map((t) => t.id); await A('update_todo', { id: t2, assign: ['me'], add_blockers: [`#${t1}`] }); await B('claim_todo', { id: t1 });
await B('update_todo', { id: t1, status: 'done', comment: 'ok' }); const o = await A('room_overview'); assert.ok(o.todos.length === 1 && !o.todos[0].blocked && o.context.length === 1 && o.scratchpads.length === 1);
await A('delete_todo', { id: t2 }); await A('delete_context', { name: 'api' }); await A('delete_scratchpad', { name: 'main' });
await call(s, token, 'send_message', { session: a.session, to: name, body: 'must survive a restart' });
console.log(`ok: room, wake (${ms} ms), delivery, ack, context, scratchpad, todos.`); l.close(); process.exit(0);

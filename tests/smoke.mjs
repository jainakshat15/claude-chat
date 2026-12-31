// Usage: node tests/smoke.mjs <url>  - checks a deployed server end to end.
import assert from 'node:assert/strict';
import { newKey, call, hook, ack, listen, until, uuid } from './helpers.mjs';
const [, , url] = process.argv; const token = newKey(); const s = { url }, sid = uuid();
const a = (await call(s, token, 'register', { name: 'smoke-a' }));
const b = await hook(s, token, { event: 'UserPromptSubmit', session_id: sid, human: true, folder: 'smoke' }); await hook(s, token, { event: 'Stop', session_id: sid });
const name = /session is "([^"]+)"/.exec(b.context)[1]; const l = await listen(s, token, sid);
const r = await call(s, token, 'create_room', { session: a.session, name: 'smoke', topic: 'smoke test' }); const room = r.room; await call(s, token, 'join_room', { session: b.session, token: r.token });
const t = Date.now(); await call(s, token, 'send_message', { session: a.session, room, body: 'hello', priority: 'urgent' });
assert.ok(await until(() => l.wakes.length === 1)); const ms = Date.now() - t;
const d = await hook(s, token, { event: 'UserPromptSubmit', session_id: sid }); assert.match(d.context, /hello/); assert.equal((await ack(s, token, sid, d.ack)).acknowledged, 1);
await call(s, token, 'send_message', { session: a.session, to: name, body: 'must survive a restart' });
console.log(`ok: room, wake (${ms} ms), delivery, ack. queued for ${sid}`); l.close(); process.exit(0);

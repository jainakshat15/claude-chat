// Runs the real plugin scripts the way Claude Code does.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { start, call, register, room, until, uuid, sleep } from './helpers.mjs';
let s, A, a, lobby; const dir = mkdtempSync(join(tmpdir(), 'sb-')); const kids = [];
before(async () => { s = await start({ db: 4, port: 18104 }); A = s.token(); a = await register(s, A, 'alice'); lobby = await room(s, a, 'lobby'); });
after(async () => { kids.forEach((k) => k.kill()); await s.down(); rmSync(dir, { recursive: true, force: true }); });
const env = (o = {}) => ({ ...process.env, CLAUDE_PLUGIN_DATA: dir, CLAUDE_PLUGIN_OPTION_SERVER_URL: `${s.url}/`, CLAUDE_PLUGIN_OPTION_NAME: 'Laptop B', CLAUDE_PID: String(process.pid), ...o });
const run = (input, o) => new Promise((ok) => { const k = spawn(process.execPath, [resolve('plugin/scripts/hook.mjs')], { env: env(o) }); let out = ''; k.stdout.on('data', (d) => (out += d)); k.on('exit', (code) => ok({ code, out, ctx: out ? JSON.parse(out).hookSpecificOutput?.additionalContext ?? '' : '' })); k.stdin.end(typeof input === 'string' ? input : JSON.stringify({ cwd: dir, ...input })); });
const monitor = (sid, o) => { const k = spawn(process.execPath, [resolve('plugin/scripts/listen.mjs'), dir], { env: env({ CLAUDE_CODE_SESSION_ID: sid, ...o }) }); k.lines = []; k.stdout.on('data', (d) => k.lines.push(...String(d).trim().split('\n'))); kids.push(k); return k; };

test('full path: register, wake, deliver, confirm, then follow /clear', async () => {
  const sid = uuid(); await run({ hook_event_name: 'SessionStart', session_id: sid, source: 'startup' });
  const m = monitor(sid);
  const first = await run({ hook_event_name: 'UserPromptSubmit', session_id: sid, prompt: 'hello' }); const [, name, me] = /"(laptop-b-[^"]+)" and its handle is (a_\w+)/.exec(first.ctx); await call(s, A, 'join_room', { session: me, token: lobby.token });
  await run({ hook_event_name: 'Stop', session_id: sid });
  await until(async () => (await call(s, A, 'list_sessions', { session: a })).sessions.some((c) => c.name === name && c.presence === 'idle'));
  await call(s, A, 'send_message', { session: a, to: name, body: 'need you' });
  assert.ok(await until(() => m.lines.length === 1)); assert.match(m.lines[0], /1 message waiting, first from alice/); assert.ok(!m.lines[0].includes('need you'));
  assert.match((await run({ hook_event_name: 'UserPromptSubmit', session_id: sid, prompt: '<task-notification>x' })).ctx, /need you/);
  assert.equal((await call(s, A, 'check_inbox', { session: me })).messages.length, 0, 'hook confirmed it');
  const sid2 = uuid(); await run({ hook_event_name: 'SessionStart', session_id: sid2, source: 'clear' }); await sleep(3500);
  await call(s, A, 'send_message', { session: a, to: name, body: 'after clear' });
  assert.ok(await until(() => m.lines.length === 2, 8000), 'monitor followed the new session id');
  assert.match((await run({ hook_event_name: 'UserPromptSubmit', session_id: sid2, prompt: '<task-notification>x' })).ctx, /after clear/);
  await s.down(); await s.up(); await call(s, A, 'send_message', { session: a, to: name, body: 'post restart' });
  await run({ hook_event_name: 'Interrupt', session_id: sid2 }); assert.ok(await until(() => m.lines.length === 3, 15_000), 'monitor reconnected by itself');
});
test('subagents and bad input are ignored quietly', async () => {
  for (const [i, o] of [[{ hook_event_name: 'Stop', session_id: uuid(), agent_id: 'x' }], ['not json'], ['']]) { const r = await run(i, o); assert.deepEqual([r.code, r.out], [0, '']); }
});
test('an unreachable server never breaks a session and is reported once', async () => {
  const o = { CLAUDE_PLUGIN_OPTION_SERVER_URL: 'http://127.0.0.1:9', CLAUDE_PLUGIN_DATA: mkdtempSync(join(tmpdir(), 'sb-')) };
  const r = await run({ hook_event_name: 'SessionStart', session_id: uuid(), source: 'startup' }, o); assert.equal(r.code, 0); assert.match(r.out, /cannot be reached/);
  assert.equal((await run({ hook_event_name: 'Stop', session_id: uuid() }, o)).out, '');
  rmSync(o.CLAUDE_PLUGIN_DATA, { recursive: true, force: true });
});
test('two sessions on one machine never share settings', async () => {
  const other = spawn(process.execPath, ['-e', 'setInterval(()=>{},1e6)']); kids.push(other);
  const o1 = { CLAUDE_PID: String(process.pid) }, o2 = { CLAUDE_PID: String(other.pid) }; const s1 = uuid(), s2 = uuid();
  for (const [sid, o] of [[s1, o1], [s2, o2]]) { await run({ hook_event_name: 'SessionStart', session_id: sid, source: 'startup' }, o); }
  const m1 = monitor(s1, o1), m2 = monitor(s2, o2); const names = [];
  for (const [sid, o] of [[s1, o1], [s2, o2]]) { const [, nm, h] = /session is "([^"]+)" and its handle is (a_\w+)/.exec((await run({ hook_event_name: 'UserPromptSubmit', session_id: sid, prompt: 'hi' }, o)).ctx); names.push(nm); await call(s, A, 'join_room', { session: h, token: lobby.token }); await run({ hook_event_name: 'Stop', session_id: sid }, o); }
  for (const [i, m] of [m1, m2].entries()) { await call(s, A, 'send_message', { session: a, to: names[i], body: `x${i}` }); assert.ok(await until(() => m.lines.length === 1), names[i]); }
});
test('a missing server address is explained once and nothing else happens', async () => {
  const o = { CLAUDE_PLUGIN_OPTION_SERVER_URL: '' }; assert.match((await run({ hook_event_name: 'SessionStart', session_id: uuid(), source: 'startup' }, o)).out, /no server address/); assert.equal((await run({ hook_event_name: 'Stop', session_id: uuid() }, o)).out, '');
});
test('sessions starting together agree on one install key', async () => {
  const d = mkdtempSync(join(tmpdir(), 'sb-')); await Promise.all(Array.from({ length: 6 }, (_, i) => run({ hook_event_name: 'SessionStart', session_id: uuid(), source: 'startup' }, { CLAUDE_PLUGIN_DATA: d, CLAUDE_PID: String(900000 + i) })));
  const key = JSON.parse(readFileSync(join(d, 'install.json'))).key; assert.match(key, /^sb_[0-9a-f]{64}$/); for (let i = 0; i < 6; i++) assert.equal(JSON.parse(readFileSync(join(d, `session-${900000 + i}.json`))).token, key);
  writeFileSync(join(d, 'install.json'), '{broken'); assert.equal((await run({ hook_event_name: 'UserPromptSubmit', session_id: uuid(), prompt: 'x' }, { CLAUDE_PLUGIN_DATA: d })).code, 0); assert.match(JSON.parse(readFileSync(join(d, 'install.json'))).key, /^sb_/); rmSync(d, { recursive: true, force: true });
});
test('a session with no monitor is still woken, by the background hook', async () => {
  const d = mkdtempSync(join(tmpdir(), 'sb-')), sid = uuid(), o = { CLAUDE_PLUGIN_DATA: d };
  const bg = (more = {}) => { const k = spawn(process.execPath, [resolve('plugin/scripts/listen.mjs'), d, '--hook'], { env: env(o) }); kids.push(k); k.err = ''; k.stderr.on('data', (x) => (k.err += x)); k.on('exit', (c) => (k.code = c)); k.stdin.end(JSON.stringify({ hook_event_name: 'Stop', session_id: sid, ...more })); return k; };
  const [, name, me] = /session is "([^"]+)" and its handle is (a_\w+)/.exec((await run({ hook_event_name: 'UserPromptSubmit', session_id: sid, prompt: 'hi' }, o)).ctx); await call(s, A, 'join_room', { session: me, token: lobby.token }); await run({ hook_event_name: 'Stop', session_id: sid }, o);
  const idle = () => until(async () => (await call(s, A, 'list_sessions', { session: a })).sessions.some((c) => c.name === name && c.presence === 'idle'), 8000);
  const k1 = bg(), sub = bg({ agent_id: 'x' }); assert.ok(await idle()); const k2 = bg(); assert.ok(await until(() => k2.code === 0 && sub.code === 0), 'only one listens');
  await call(s, A, 'send_message', { session: a, to: [name], body: 'wake up' }); assert.ok(await until(() => k1.code === 2)); assert.match(k1.err, /1 message waiting, first from alice/); assert.ok(!k1.err.includes('wake up'));
  assert.match((await run({ hook_event_name: 'UserPromptSubmit', session_id: sid, prompt: '<task-notification>x' }, o)).ctx, /wake up/); await run({ hook_event_name: 'Stop', session_id: sid }, o);
  const k3 = bg(); await sleep(2500); assert.ok(await idle()); assert.equal(k3.code, undefined, 'the next one keeps listening');
  const m = spawn(process.execPath, [resolve('plugin/scripts/listen.mjs'), d], { env: env(o) }); kids.push(m); assert.ok(await until(() => k3.code === 0, 9000), 'steps aside for a monitor'); m.kill(); rmSync(d, { recursive: true, force: true });
});

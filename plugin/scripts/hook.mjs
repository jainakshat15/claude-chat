// Runs at natural points in a session, hands waiting messages to Claude, then
// confirms them. If this process dies before confirming, the server resends.
// It must never break a session: every failure path exits 0.
import { spawnSync } from 'node:child_process';
import { readdirSync, statSync, unlinkSync } from 'node:fs';
import { hostname } from 'node:os';
import { basename, join } from 'node:path';
import { cleanUrl, installKey, paths, read, write } from './common.mjs';

const BREAKER_MS = 30_000;

const git = (cwd, ...args) => {
  const r = spawnSync('git', ['-C', cwd, ...args], { encoding: 'utf8', timeout: 1500, windowsHide: true });
  return r.status === 0 ? r.stdout.trim() : '';
};

/** "owner/repo" only, so credentials embedded in a remote URL never leave the machine. */
const repoName = (cwd) => {
  const m = git(cwd, 'remote', 'get-url', 'origin').match(/([^/:@\s]+\/[^/:@\s]+?)(?:\.git)?\/?$/);
  return m ? m[1] : '';
};

/** The cursor of a check_inbox result in this batch proves Claude Code received it. */
const seenCursor = (input) => {
  let max = 0;
  for (const c of input.tool_calls ?? []) {
    if (!/switchboard.*check_inbox$/.test(c?.tool_name ?? '')) continue;
    const text = JSON.stringify(c.tool_response ?? '');
    for (const m of text.matchAll(/cursor\\*"\s*:\s*(\d+)/g)) max = Math.max(max, Number(m[1]));
  }
  return max;
};

const prune = (dir) => {
  for (const f of readdirSync(dir)) {
    if (!/^(session|listener)-\d+\.json$|\.tmp$/.test(f)) continue;
    const p = join(dir, f);
    if (Date.now() - statSync(p).mtimeMs > 14 * 86_400_000) unlinkSync(p);
  }
};

const main = async () => {
  let raw = '';
  for await (const c of process.stdin) raw += c;
  const input = JSON.parse(raw);
  // Subagents share the session id; delivering to them would hide messages from the main session.
  if (input.agent_id) return;

  const dir = process.env.CLAUDE_PLUGIN_DATA;
  if (!dir) return;
  const p = paths(dir);
  const url = cleanUrl(process.env.CLAUDE_PLUGIN_OPTION_SERVER_URL ?? process.env.CLAUDE_PLUGIN_OPTION_server_url);
  const event = input.hook_event_name;
  if (!/^https?:\/\/[^/]/.test(url)) {
    if (event === 'SessionStart') process.stdout.write(JSON.stringify({ systemMessage: 'Switchboard has no server address yet. Run /plugin configure switchboard@switchboard and enter the one from your invitation.' }));
    return;
  }
  const token = installKey(p.key);
  const label = process.env.CLAUDE_PLUGIN_OPTION_NAME || process.env.CLAUDE_PLUGIN_OPTION_name || hostname().split('.')[0];

  const person = String(process.env.CLAUDE_PLUGIN_OPTION_PERSON_KEY ?? process.env.CLAUDE_PLUGIN_OPTION_person_key ?? '').trim();

  const saved = read(p.session);
  const before = saved?.sid ?? '';
  if (event === 'SessionStart') try { prune(dir); } catch { /* housekeeping only */ }
  // The monitor cannot read plugin settings or see a changed session id, so both are
  // handed over in an owner-only file. One file per session: sessions never share state.
  if (before !== input.session_id || saved.url !== url || saved.token !== token || (saved.person ?? '') !== person) write(p.session, { sid: input.session_id, url, token, person });

  // After a failure, skip the mid-turn checks briefly so an outage cannot slow every tool call.
  const downAt = read(p.down)?.at ?? 0;
  if (event === 'PostToolBatch' && Date.now() - downAt < BREAKER_MS) return;

  const call = async (path, body, ms) => {
    const r = await fetch(url + path, {
      method: 'POST',
      headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json', ...(person && { 'x-switchboard-person': person }) },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(ms),
      redirect: 'error',
    });
    if (!r.ok) throw Object.assign(new Error(`HTTP ${r.status}`), { status: r.status, why: r.status === 403 ? (await r.json().catch(() => ({}))).error : '' });
    return r.json();
  };

  const starts = event === 'SessionStart' || event === 'UserPromptSubmit';
  const body = {
    event,
    session_id: input.session_id,
    // /clear issues a new id in the same process; pass the old one so the identity carries over.
    previous: event === 'SessionStart' && input.source === 'clear' ? before : '',
    source: input.source ?? '',
    human: event === 'UserPromptSubmit' && !/^\s*<(task-notification|cross-session-message|system-reminder)/.test(input.prompt ?? ''),
    label,
    folder: basename(input.cwd ?? ''),
    repo: starts ? repoName(input.cwd ?? '.') : '',
    branch: starts ? git(input.cwd ?? '.', 'rev-parse', '--abbrev-ref', 'HEAD') : '',
    seen: event === 'PostToolBatch' ? seenCursor(input) : 0,
  };

  let res;
  try {
    res = await call('/v1/hook', body, 4000);
    if (downAt) try { unlinkSync(p.down); } catch { /* already gone */ }
  } catch (e) {
    write(p.down, { at: Date.now() });
    if (event === 'SessionStart') {
      process.stdout.write(JSON.stringify({ systemMessage: e.why ? `Switchboard: ${String(e.why).slice(0, 300)}` : `Switchboard is offline: ${e.status ? `the server answered ${e.status}` : 'the server cannot be reached'}. Messages from other sessions will not arrive.` }));
    }
    return;
  }
  if (!res.context) return;
  const out = JSON.stringify({ hookSpecificOutput: { hookEventName: event, additionalContext: res.context } });
  await new Promise((ok, bad) => process.stdout.write(out, (e) => (e ? bad(e) : ok())));
  if (res.ack?.length) await call('/v1/ack', { session_id: input.session_id, ids: res.ack }, 3000);
};

main().catch(() => {}).finally(() => { process.exitCode = 0; });

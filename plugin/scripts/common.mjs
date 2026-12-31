import { randomBytes } from 'node:crypto';
import { chmodSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

export const read = (file) => {
  try { return JSON.parse(readFileSync(file, 'utf8')); } catch { return null; }
};

/** Atomic, owner-only write: another process never sees half a file. */
export const write = (file, value) => {
  const tmp = `${file}.${process.pid}.tmp`;
  writeFileSync(tmp, JSON.stringify(value), { mode: 0o600 });
  try { chmodSync(tmp, 0o600); } catch { /* not supported on Windows */ }
  renameSync(tmp, file);
};

export const paths = (dir) => {
  mkdirSync(dir, { recursive: true });
  // CLAUDE_PID is the Claude Code process, shared by its hooks and its monitor.
  const pid = process.env.CLAUDE_PID || String(process.ppid);
  return { key: join(dir, 'install.json'), session: join(dir, `session-${pid}.json`), listener: join(dir, `listener-${pid}.json`), down: join(dir, 'down.json') };
};

/** A random key this install makes for itself; it only links this install's requests together. */
export const installKey = (file) => {
  const valid = (k) => /^sb_[0-9a-f]{64}$/.test(k ?? '');
  if (valid(read(file)?.key)) return read(file).key;
  const key = `sb_${randomBytes(32).toString('hex')}`;
  try {
    // Exclusive: if two sessions start together, the first key wins and both use it.
    writeFileSync(file, JSON.stringify({ key }), { mode: 0o600, flag: 'wx' });
    return key;
  } catch {
    for (let i = 0; i < 20; i++) {
      const k = read(file)?.key;
      if (valid(k)) return k;
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);
    }
    write(file, { key }); // Unreadable or damaged: start over.
    return key;
  }
};

export const cleanUrl = (u) => String(u || '').trim().replace(/\/+$/, '').replace(/\/mcp$/, '');

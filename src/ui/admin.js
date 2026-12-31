'use strict';
// No libraries. All text from sessions goes through textContent, never through HTML.
const NS = 'http://www.w3.org/2000/svg';
const $ = (s, el = document) => el.querySelector(s);
const put = (e, attrs, kids) => {
  for (const [k, v] of Object.entries(attrs ?? {})) {
    if (v == null || v === false) continue;
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k === 'c') e.style.setProperty('--c', v);
    else if (k === 'value') e.value = v;
    else e.setAttribute(k, v === true && !k.startsWith('aria-') ? '' : v);
  }
  e.append(...kids.flat(9).filter((x) => x != null && x !== false).map((x) => (x instanceof Node ? x : String(x))));
  return e;
};
const h = (tag, attrs, ...kids) => put(document.createElement(tag), attrs, kids);
const g = (tag, attrs, ...kids) => put(document.createElementNS(NS, tag), attrs, kids);
const calm = matchMedia('(prefers-reduced-motion: reduce)');
const CORDS = ['#e2604a', '#5da2e0', '#e8a93a', '#7fc79a', '#b08fe0', '#e58fb0', '#58c4c8', '#d8c39a', '#f08a4b', '#a3b85c'];
const MAX_EVENTS = 5000, SHOWN = 250;

let S = null;            // Last state from the server.
let events = [];         // Everything since this page was opened, oldest first.
let tab = 'live', room = null, roomTab = 'messages', roomData = null, pick = null, showOff = false;
let settled = false; // True once the first full list of who is connected has arrived.
let up = false, source = null, received = 0;
const filter = { text: '', kind: '', room: '' };
const reads = new Map(); // Message id -> sessions that confirmed it.

const api = async (path, body) => {
  const r = await fetch(`/admin/api/${path}`, body === undefined ? {} : { method: 'POST', headers: { 'content-type': 'application/json', 'x-switchboard-admin': '1' }, body: JSON.stringify(body) });
  const v = await r.json().catch(() => ({}));
  if (r.status === 401 && path !== 'login') { signIn(); throw new Error('Sign in again'); }
  if (!r.ok) throw new Error(v.error ?? `The server answered ${r.status}`);
  return v;
};
let toastTimer;
const toast = (t) => { const e = $('#toast'); e.textContent = t; e.className = 'on'; clearTimeout(toastTimer); toastTimer = setTimeout(() => { e.className = ''; }, 3500); };
const tryTo = async (f) => { try { return await f(); } catch (e) { toast(e.message); } };

const session = (id) => S.byId.get(id);
const nameOf = (id) => session(id)?.name ?? 'someone';
const online = (s) => s.presence !== 'off';
const PRESENCE = { idle: 'Connected', busy: 'Working', off: 'Not connected' };
/** Colours follow the order rooms were created in, so rooms side by side differ. */
const color = (name) => CORDS[(S?.order.get(name) ?? 0) % CORDS.length];
const clock = (t) => { const d = new Date(t), today = new Date().toDateString() === d.toDateString(); return today ? d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit' }) : d.toLocaleString([], { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' }); };
const ago = (t) => { const s = Math.max(0, (Date.now() - t) / 1000); return !t ? 'never' : s < 60 ? 'just now' : s < 3600 ? `${s / 60 | 0} min ago` : s < 86400 ? `${s / 3600 | 0} h ago` : `${s / 86400 | 0} days ago`; };
const count = (n, one) => `${n} ${one}${n === 1 ? '' : 's'}`;
const cut = (s, n) => (s.length > n ? `${s.slice(0, n - 1)}…` : s);

// ---- sign in

function signIn(message = '') {
  source?.close(); source = null; S = null;
  const err = h('p', { class: 'err', role: 'alert' }, message);
  const form = h('form', { onsubmit: async (e) => {
    e.preventDefault(); err.textContent = '';
    try { await api('login', { user: form.user.value, password: form.password.value }); events = []; await start(); } catch (x) { err.textContent = x.message; }
  } },
  g('svg', { viewBox: '0 0 340 92', 'aria-hidden': 'true' },
    g('path', { class: 'cord', d: 'M40 24C40 110 300 -10 300 66', stroke: CORDS[0] }), g('path', { class: 'cord', d: 'M170 24C170 90 40 20 40 66', stroke: CORDS[2] }),
    [40, 170, 300].map((x) => g('circle', { class: 'ring', cx: x, cy: 20, r: 11 })), g('circle', { cx: 300, cy: 70, r: 9, fill: CORDS[0] }), g('circle', { cx: 40, cy: 70, r: 9, fill: CORDS[2] })),
  h('h1', {}, 'Switchboard'),
  h('label', {}, 'Admin ID', h('input', { name: 'user', autocomplete: 'username', required: true, autofocus: true })),
  h('label', {}, 'Password', h('input', { name: 'password', type: 'password', autocomplete: 'current-password', required: true })),
  h('button', { class: 'btn' }, 'Sign in'), err);
  $('#app').replaceChildren(h('div', { class: 'gate' }, form));
  form.user.focus();
}

// ---- data

function take(s) {
  for (const x of s.sessions) x.rooms = [];
  s.byId = new Map(s.sessions.map((x) => [x.id, x]));
  s.byName = new Map(s.sessions.map((x) => [x.name, x]));
  s.order = new Map([...s.rooms].sort((x, y) => x.created - y.created).map((r, i) => [r.name, i]));
  for (const r of s.rooms) for (const m of r.members) s.byId.get(m)?.rooms.push(r.name);
  S = s;
}
const refresh = async () => { take(await api('state')); if (room && !S.rooms.some((r) => r.name === room)) { room = null; roomData = null; } draw(); };
let pending;
// Several changes at once lead to one refresh.
const refreshSoon = () => { clearTimeout(pending); pending = setTimeout(() => tryTo(refresh), 700); };

function connect() {
  source?.close(); settled = false;
  const es = source = new EventSource('/admin/api/events');
  let lost = false;
  es.onopen = () => { up = true; facts(); if (lost) refreshSoon(); lost = false; };
  es.onerror = () => { up = false; lost = true; settled = false; facts(); if (es.readyState === 2 && source === es) setTimeout(() => S && tryTo(async () => { await refresh(); connect(); }), 4000); };
  es.onmessage = (m) => { if (S) handle(JSON.parse(m.data)); };
}

function add(e) {
  e.n = ++received; e.at ??= Date.now();
  events.push(e);
  if (events.length > MAX_EVENTS) events.splice(0, events.length - MAX_EVENTS);
  if (tab === 'live') feedAdd(e);
}

function handle(e) {
  if (e.t === 'presence') {
    let unknown = false;
    for (const [id, p] of Object.entries(e.set)) {
      const s = session(id);
      if (!s) { unknown = true; continue; }
      if (s.presence === p) continue;
      if (settled && (p === 'off' || s.presence === 'off')) add({ t: 'event', by: s.name, what: p === 'off' ? 'disconnected' : 'connected' });
      s.presence = p; s.seen = Date.now();
    }
    settled = true;
    if (unknown) refreshSoon();
    facts(); if (tab === 'live') drawBoard(); else if (tab === 'sessions') draw();
  } else if (e.t === 'message') {
    add(e); pulse(e);
    if (room && e.room === room && roomData && tab === 'rooms') { roomData.messages.push(e); if (roomTab === 'messages') drawRoom(); }
  } else if (e.t === 'read') {
    const ids = e.ids.length ? e.ids : events.filter((x) => x.t === 'message' && x.id <= e.through && x.to_ids?.includes(e.by_id)).map((x) => x.id);
    for (const id of ids) { if (!reads.has(id)) reads.set(id, new Set()); reads.get(id).add(e.by_id); receipt(id); }
    if (reads.size > MAX_EVENTS) reads.delete(reads.keys().next().value);
  } else {
    if (e.what) add({ ...e, t: 'event', by: e.by ?? nameOf(e.by_id) });
    if (e.t === 'changed') refreshSoon();
    if (e.t === 'board' && e.room === room && tab === 'rooms') tryTo(openRoom);
  }
}

// ---- frame

const TABS = { live: 'Live', rooms: 'Rooms', sessions: 'Sessions', people: 'People' };
function facts() {
  const el = $('.facts'); if (!el || !S) return;
  const on = S.sessions.filter(online).length;
  el.replaceChildren(h('span', { class: `line ${up ? 'up' : ''}` }, up ? 'Live' : 'Reconnecting'),
    h('span', {}, h('b', {}, on), ` connected`), h('span', {}, h('b', {}, S.rooms.length), S.rooms.length === 1 ? ' room' : ' rooms'),
    h('button', { class: 'btn small', onclick: () => tryTo(async () => { await api('logout', {}); signIn(); }) }, 'Sign out'));
}
function frame() {
  $('#app').replaceChildren(h('div', { class: 'shell' },
    h('header', { class: 'bar' }, h('h1', {}, 'Switchboard'),
      h('div', { class: 'tabs', role: 'tablist' }, Object.entries(TABS).map(([k, v]) => h('button', { role: 'tab', id: `tab-${k}`, onclick: () => go(k) }, v))),
      h('div', { class: 'facts' })), h('main', {})));
}
function go(t) { tab = t; draw(); if (t === 'rooms' && room) tryTo(openRoom); }
function draw() {
  if (!S) return;
  for (const k of Object.keys(TABS)) $(`#tab-${k}`).setAttribute('aria-selected', k === tab);
  facts();
  if (tab === 'live' && $('.live')) { drawBoard(); drawFilters(); return; }
  ({ live: drawLive, rooms: drawRooms, sessions: drawSessions, people: drawPeople })[tab]();
}

// ---- live: the switchboard

const paths = new Map(); // "session|room" -> cord
let spots = new Map();

function drawLive() {
  $('main').replaceChildren(h('div', { class: 'live' },
    h('section', { class: 'board', 'aria-label': 'Who is connected to whom' }),
    h('section', { class: 'feed', 'aria-label': 'Messages and events' }, h('div', { class: 'filters' }), h('ol', { class: 'items' }))));
  drawBoard(); drawFilters(); drawFeed();
  new ResizeObserver(() => { const b = $('.board'); if (b && b.clientWidth !== drawBoard.width) drawBoard(); }).observe($('.board'));
}

function drawBoard() {
  const box = $('.board'); if (!box) return;
  const active = document.activeElement?.dataset?.key;
  const all = S.sessions.filter((s) => showOff || online(s));
  const hidden = S.sessions.length - S.sessions.filter(online).length;
  const tools = h('div', { class: 'tools' }, h('span', { class: 'key' }, h('i', { class: 'idle' }), 'connected'), h('span', { class: 'key' }, h('i', { class: 'busy' }), 'working'),
    pick && h('button', { class: 'btn small', onclick: () => choose(null) }, 'Show all'),
    h('label', {}, h('input', { type: 'checkbox', checked: showOff, onchange: (e) => { showOff = e.target.checked; drawBoard(); } }), `Show ${hidden} not connected`));
  drawBoard.width = box.clientWidth; paths.clear(); spots = new Map();
  if (!all.length) {
    box.replaceChildren(tools, h('div', { class: 'empty' }, h('h3', {}, 'No sessions are connected'), 'Sockets light up here when someone with the plugin opens Claude Code and sends a first prompt.'));
    return;
  }
  // Sessions of one person or laptop sit next to each other.
  const owner = (s) => s.person ?? s.install;
  all.sort((a, b) => owner(a).localeCompare(owner(b)) || a.name.localeCompare(b.name));
  const ids = new Set(all.map((s) => s.id));
  const rooms = S.rooms.filter((r) => r.members.some((m) => ids.has(m)));
  const W = Math.max(box.clientWidth, 280), cw = 118, cols = Math.max(2, Math.floor((W - 24) / cw)), cell = (W - 24) / Math.min(cols, Math.max(all.length, 2));
  const rows = Math.ceil(all.length / cols), rcols = Math.max(1, Math.min(rooms.length, Math.floor((W - 24) / 150))), rcell = (W - 24) / rcols, rrows = Math.ceil(rooms.length / rcols);
  all.forEach((s, i) => spots.set(s.id, [12 + cell * (i % cols + .5), 62 + Math.floor(i / cols) * 104]));
  const free = Math.max(120, box.clientHeight - 60 - (40 + rows * 104) - rrows * 74);
  const floor = 40 + rows * 104 + Math.min(free, 420);
  rooms.forEach((r, i) => spots.set(`#${r.name}`, [12 + rcell * (i % rcols + .5), floor + Math.floor(i / rcols) * 74]));
  const H = floor + Math.max(rrows, 1) * 74;
  const on = new Set();
  if (pick) {
    on.add(pick);
    for (const r of rooms) if (pick === `#${r.name}` || r.members.includes(pick)) { on.add(`#${r.name}`); r.members.forEach((m) => on.add(m)); }
  }
  const cords = [], shades = [];
  for (const r of rooms) for (const m of r.members) {
    if (!ids.has(m)) continue;
    const [x1, y1] = spots.get(m), [x2, y2] = spots.get(`#${r.name}`), lane = (S.byId.get(m).rooms.indexOf(r.name) - (S.byId.get(m).rooms.length - 1) / 2) * 6;
    const d = `M${x1 + lane} ${y1 + 5}C${x1 + lane} ${y1 + (y2 - y1) * .75} ${x2} ${y1 + (y2 - y1) * .35} ${x2} ${y2}`;
    const p = g('path', { class: `cord ${pick && (pick === m || pick === `#${r.name}`) ? 'on' : ''}`, d, stroke: color(r.name) });
    shades.push(g('path', { class: 'shade', d, transform: 'translate(2 4)' })); cords.push(p); paths.set(`${m}|${r.name}`, p);
  }
  const press = (key) => ({ tabindex: 0, role: 'button', 'data-key': key, onclick: () => choose(key), onkeydown: (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); choose(key); } } });
  const fit = Math.floor(cell / 7.6);
  const jacks = all.map((s) => { const [x, y] = spots.get(s.id);
    return g('g', { class: `jack ${s.presence} ${on.has(s.id) ? 'on' : ''}`, ...press(s.id), 'aria-label': `${s.name}, ${PRESENCE[s.presence]}` },
      g('title', {}, [s.name, PRESENCE[s.presence], s.person, s.repo && `${s.repo} ${s.branch ?? ''}`, s.working_on].filter(Boolean).join('\n')),
      g('circle', { class: 'lampglass', cx: x + 25, cy: y, r: 6 }), g('circle', { class: 'ring', cx: x, cy: y, r: 12 }),
      g('text', { class: 'who', x, y: y - 38 }, cut(s.name, fit)), g('text', { class: 'sub', x, y: y - 22 }, cut(s.person ?? s.branch ?? '', fit)));
  });
  const plugs = rooms.map((r) => { const [x, y] = spots.get(`#${r.name}`);
    return g('g', { class: `room ${on.has(`#${r.name}`) ? 'on' : ''}`, ...press(`#${r.name}`), 'aria-label': `Room ${r.name}, ${count(r.members.length, 'member')}` }, g('title', {}, `${r.name}\n${r.topic}`),
      g('rect', { class: 'cap', x: x - 9, y: y - 3, width: 18, height: 26, rx: 5, fill: color(r.name) }), g('rect', { x: x - 4, y: y + 23, width: 8, height: 7, fill: '#c89b45' }),
      g('text', { class: 'plug', x, y: y + 47 }, cut(r.name, Math.floor(rcell / 8))), r.paused && g('text', { class: 'sub', x, y: y + 62 }, 'paused'));
  });
  const svg = g('svg', { viewBox: `0 0 ${W} ${H}`, height: H, class: pick ? 'dim' : '' }, shades, cords, jacks, plugs, g('g', { id: 'pulses' }));
  box.replaceChildren(tools, svg);
  if (active) box.querySelector(`[data-key="${CSS.escape(active)}"]`)?.focus();
}

function choose(key) {
  pick = pick === key ? null : key;
  filter.room = pick?.startsWith('#') ? pick.slice(1) : ''; filter.session = pick && !pick.startsWith('#') ? pick : '';
  drawBoard(); drawFilters(); drawFeed();
}

/** A light runs from the sender to the room and on to everyone who gets the message. */
function pulse(m) {
  const layer = $('#pulses'); if (!layer || document.hidden) return;
  const run = (path, back, stroke, done) => {
    const len = path.getTotalLength(), dot = g('circle', { class: 'pulse', r: 5.5, stroke }), t0 = performance.now(), ms = calm.matches ? 1 : 620;
    const home = $('#pulses') ?? layer; home.append(dot);
    const step = (now) => {
      const t = Math.min(1, (now - t0) / ms), k = t * t * (3 - 2 * t), at = path.getPointAtLength(len * (back ? 1 - k : k));
      dot.setAttribute('cx', at.x); dot.setAttribute('cy', at.y);
      if (t < 1) requestAnimationFrame(step); else { dot.remove(); done?.(); }
    };
    requestAnimationFrame(step);
  };
  if (m.room) {
    const c = color(m.room), out = () => m.to_ids.forEach((id) => { const p = paths.get(`${id}|${m.room}`); if (p) run(p, true, c); });
    const first = paths.get(`${m.from_id}|${m.room}`);
    if (first) run(first, false, c, out); else out();
  } else for (const id of m.to_ids) {
    const a = spots.get(m.from_id), b = spots.get(id); if (!a || !b) continue;
    const p = g('path', { class: 'whisper', d: `M${a[0]} ${a[1]}Q${(a[0] + b[0]) / 2} ${Math.max(a[1], b[1]) + 110} ${b[0]} ${b[1]}` });
    layer.append(p); run(p, false, '#ffe9a8', () => setTimeout(() => p.remove(), 2500));
  }
}

// ---- live: the feed

const matches = (e) => {
  if (filter.kind === 'messages' && e.t !== 'message') return false;
  if (filter.kind === 'events' && e.t === 'message') return false;
  if (filter.room && e.room !== filter.room) return false;
  if (filter.session) { const n = nameOf(filter.session); if (e.from_id !== filter.session && !e.to_ids?.includes(filter.session) && e.from !== n && e.by !== n && !(e.to ?? '').split(', ').includes(n)) return false; }
  const q = filter.text.toLowerCase();
  return !q || [e.from, e.to, e.room, e.body, e.by, e.what].some((x) => x?.toLowerCase().includes(q));
};
function drawFilters() {
  const box = $('.filters'); if (!box) return;
  const typing = document.activeElement?.name === 'q';
  if (typing) return;
  box.replaceChildren(
    h('input', { name: 'q', type: 'search', placeholder: 'Search messages', 'aria-label': 'Search messages', value: filter.text, oninput: (e) => { filter.text = e.target.value; drawFeed(); } }),
    h('select', { 'aria-label': 'What to show', onchange: (e) => { filter.kind = e.target.value; drawFeed(); } }, [['', 'Everything'], ['messages', 'Messages'], ['events', 'Events']].map(([v, t]) => h('option', { value: v, selected: filter.kind === v }, t))),
    h('button', { class: 'btn', onclick: () => { events = []; drawFeed(); } }, 'Clear'));
}
function view(e, fresh) {
  if (e.t !== 'message') return h('li', { class: `item event ${fresh ? 'new' : ''}`, c: e.room ? color(e.room) : null }, h('div', { class: 'head' }, h('span', {}, h('b', {}, e.by), ` ${e.what}`, e.room && ` in ${e.room}`), h('time', {}, clock(e.at))));
  const body = h('div', { class: 'body cut' }, e.body || h('span', { class: 'note' }, 'Text is hidden on this server'));
  body.addEventListener('click', () => { if (!getSelection().toString()) body.classList.toggle('cut'); });
  return h('li', { class: `item ${fresh ? 'new' : ''}`, c: e.room ? color(e.room) : null, 'data-id': e.id },
    h('div', { class: 'head' }, h('b', {}, e.from), h('span', { class: 'note' }, 'to ', e.room ?? e.to), h('time', {}, clock(e.at))), body, h('div', { class: 'note receipt' }, seen(e)));
}
const seen = (e) => { if (!e.to_ids) return ''; const n = e.to_ids.filter((i) => reads.get(e.id)?.has(i)).length; return !e.to_ids.length ? 'Nobody else is in the room' : n === e.to_ids.length ? 'Received by everyone' : `Received by ${n} of ${e.to_ids.length}`; };
function receipt(id) { const e = events.findLast((x) => x.id === id && x.t === 'message'), el = $(`.items [data-id="${id}"] .receipt`); if (e && el) el.textContent = seen(e); }
function drawFeed() {
  const ol = $('.items'); if (!ol) return;
  const list = events.filter(matches), shown = list.slice(-SHOWN).reverse();
  ol.replaceChildren(...shown.map((e) => view(e)));
  if (list.length > SHOWN) ol.append(h('li', { class: 'item note' }, `Showing the newest ${SHOWN} of ${list.length}. Search to find older ones.`));
  if (!shown.length) ol.append(h('li', { class: 'empty' }, h('h3', {}, events.length ? 'Nothing matches' : 'No messages yet'), events.length ? 'Clear the search, or choose Show all on the board.' : 'Messages appear here the moment they are sent. They stay until you reload this page.'));
}
function feedAdd(e) {
  const ol = $('.items'); if (!ol || !matches(e)) return;
  if (ol.querySelector('.empty')) ol.replaceChildren();
  const top = ol.scrollTop, before = ol.scrollHeight;
  ol.prepend(view(e, true));
  while (ol.children.length > SHOWN) ol.lastChild.remove();
  if (top > 10) ol.scrollTop = top + ol.scrollHeight - before; // Do not move what is being read.
}

// ---- dialogs

function ask(title, text, button, { input, bad } = {}) {
  return new Promise((ok) => {
    const field = input && h('input', { 'aria-label': input, placeholder: input, required: true, maxlength: 40 });
    const d = h('dialog', {}, h('form', { method: 'dialog', onsubmit: () => { d.returnValue = 'yes'; } }, h('h2', {}, title), h('p', { class: 'note' }, text), field,
      h('div', { class: 'row' }, h('button', { type: 'button', class: 'btn', onclick: () => d.close('') }, 'Cancel'), h('button', { class: `btn ${bad ? 'bad' : 'main'}`, value: 'yes' }, button))));
    d.addEventListener('close', () => { ok(d.returnValue === 'yes' ? (field ? field.value : true) : null); d.remove(); });
    document.body.append(d); d.showModal();
  });
}
function reveal(title, text, secret) {
  const d = h('dialog', {}, h('h2', {}, title), h('p', { class: 'note' }, text), h('code', {}, secret),
    h('div', { class: 'row' }, h('button', { class: 'btn', onclick: async () => { try { await navigator.clipboard.writeText(secret); toast('Copied'); } catch { toast('Select the text and copy it'); } } }, 'Copy'), h('button', { class: 'btn main', onclick: () => d.close() }, 'Done')));
  d.addEventListener('close', () => d.remove());
  document.body.append(d); d.showModal();
}
const act = (body, done) => tryTo(async () => { const v = await api('action', body); if (done) toast(done); await refresh(); return v; });

// ---- rooms

function drawRooms() {
  if (!S.rooms.length) { $('main').replaceChildren(h('div', { class: 'empty' }, h('h3', {}, 'No rooms yet'), 'Ask Claude to “create a Switchboard room for the login work”. It appears here right away.')); return; }
  room ??= S.rooms[0].name;
  $('main').replaceChildren(h('div', { class: 'rooms' },
    h('nav', { class: 'list', 'aria-label': 'Rooms' }, S.rooms.map((r) => h('button', { c: color(r.name), 'aria-current': r.name === room, onclick: () => { room = r.name; roomData = null; draw(); tryTo(openRoom); } }, h('b', {}, r.name), h('span', { class: 'note' }, `${count(r.members.length, 'member')}, active ${ago(r.active)}`)))),
    h('section', { class: 'detail' })));
  drawRoom();
  if (!roomData) tryTo(openRoom);
}
async function openRoom() { const want = room; const d = await api(`room?name=${encodeURIComponent(want)}`); if (room === want) { roomData = d; drawRoom(); } }

function drawRoom() {
  const box = $('.detail'), r = S.rooms.find((x) => x.name === room); if (!box || !r) return;
  const tok = async (replace) => {
    if (replace && !await ask(`Replace the token of ${r.name}?`, 'The old token stops working. Current members stay in the room.', 'Replace token')) return;
    const v = await act({ do: replace ? 'replace_token' : 'show_token', room: r.name });
    if (v) reveal(`Token for ${r.name}`, 'Anyone with this token can join and read the room. Send it privately.', v.token);
  };
  const D = roomData;
  const parts = { messages: ['Messages'], context: ['Context', D?.context.length], pads: ['Scratchpads', D?.pads.length], todos: ['Todos', D?.todos.length], members: ['Members', r.members.length] };
  const none = (t, x) => h('div', { class: 'empty' }, h('h3', {}, t), x);
  const docs = (l, t) => (l.length ? l.map((d) => h('article', { class: 'doc' }, h('h3', {}, d.name), h('span', { class: 'note' }, `Version ${d.version}, changed ${ago(d.at)} by ${d.by}`), h('pre', {}, d.text || `${d.characters} characters, hidden on this server`))) : none(t, 'Sessions in this room can add them by asking Claude.'));
  const body = !D ? h('p', { class: 'note' }, 'Loading…') : {
    messages: () => (D.messages.length ? [D.more && h('p', {}, h('button', { class: 'btn', onclick: () => tryTo(async () => { const o = await api(`room?name=${encodeURIComponent(r.name)}&before=${D.messages[0].id}`); D.messages.unshift(...o.messages); D.more = o.more; drawRoom(); }) }, 'Show older messages')),
      h('ol', { class: 'items' }, D.messages.map((m) => view({ ...m, t: 'message', to_ids: null })))] : none('No messages in this room yet', 'They appear here as soon as someone sends one.')),
    context: () => docs(D.context, 'No shared context yet'), pads: () => docs(D.pads, 'No scratchpads yet'),
    todos: () => (D.todos.length ? D.todos.map((t) => h('article', { class: 'doc' }, h('div', { class: 'row' }, h('h3', {}, `#${t.id} ${t.title}`), h('span', { class: 'tag' }, { todo: 'To do', in_progress: 'In progress', done: 'Done' }[t.status] ?? t.status), t.blocked && h('span', { class: 'tag warn' }, 'Blocked')),
      h('span', { class: 'note' }, `${t.assigned.length ? `Assigned to ${t.assigned.join(', ')}` : 'Not assigned'}, changed ${ago(t.at)}`), t.details && h('div', { class: 'body' }, t.details),
      (t.blockers ?? []).filter((b) => b.open).map((b) => h('div', { class: 'note' }, `Waiting for ${b.todo ? `#${b.todo} ${b.title}` : b.text}`)), (t.comments ?? []).map((c) => h('div', { class: 'body' }, h('b', {}, c.by), ` ${c.text} `, h('span', { class: 'note' }, c.at))))) : none('No todos yet', 'Sessions in this room can add them by asking Claude.')),
    members: () => h('div', { class: 'scroll' }, h('table', {}, h('tbody', {}, r.members.map((id) => { const s = session(id); return h('tr', {}, h('td', {}, h('span', { class: `dot ${s?.presence ?? 'off'}` }), s?.name ?? 'Expired session', id === r.owner && h('span', { class: 'note' }, ' created this room')), h('td', { class: 'note' }, s?.person ?? ''),
      h('td', { class: 'end' }, s && h('button', { class: 'btn small bad', onclick: async () => { if (await ask(`Remove ${s.name} from ${r.name}?`, 'The room also gets a new token, so the old one cannot be used to come back.', 'Remove', { bad: true })) act({ do: 'remove_member', room: r.name, session: id }, `Removed ${s.name}`); } }, 'Remove'))); })))),
  }[roomTab]();
  box.replaceChildren(h('div', { class: 'row top' }, h('div', {}, h('h2', {}, r.name), h('span', { class: 'note' }, [r.topic, r.paused && 'Paused: nobody can send', `Created ${ago(r.created)}`].filter(Boolean).join(' · '))),
    h('div', { class: 'row' }, h('button', { class: 'btn', onclick: () => tok(false) }, 'Show token'), h('button', { class: 'btn', onclick: () => tok(true) }, 'Replace token'),
      h('button', { class: 'btn', onclick: () => act({ do: 'pause_room', room: r.name, on: !r.paused }, r.paused ? 'Resumed' : 'Paused') }, r.paused ? 'Resume' : 'Pause'),
      h('button', { class: 'btn bad', onclick: async () => { if (await ask(`Delete ${r.name}?`, 'Its messages, context, scratchpads and todos are deleted for everyone. This cannot be undone.', 'Delete room', { bad: true })) act({ do: 'delete_room', room: r.name }, `Deleted ${r.name}`); } }, 'Delete'))),
  h('div', { class: 'sub-tabs', role: 'tablist' }, Object.entries(parts).map(([k, [t, n]]) => h('button', { role: 'tab', 'aria-selected': k === roomTab, onclick: () => { roomTab = k; drawRoom(); } }, n ? `${t} ${n}` : t))), ...[body].flat(9).filter(Boolean));
}

// ---- sessions

function drawSessions() {
  const list = [...S.sessions].sort((a, b) => online(b) - online(a) || b.seen - a.seen);
  const blocked = new Set(S.blocked);
  const directs = (s) => tryTo(async () => { const v = await api(`direct?session=${s.id}`);
    const d = h('dialog', {}, h('h2', {}, `Direct messages of ${s.name}`), v.messages.length ? h('ol', { class: 'items' }, v.messages.map((m) => view({ ...m, t: 'message' }))) : h('p', { class: 'note' }, 'None. Messages sent to a whole room are under Rooms.'), h('div', { class: 'row' }, h('button', { class: 'btn main', onclick: () => d.close() }, 'Close')));
    d.addEventListener('close', () => d.remove()); document.body.append(d); d.showModal(); });
  $('main').replaceChildren(h('div', { class: 'page' }, h('div', { class: 'row top' }, h('h2', {}, 'Sessions')),
    !list.length ? h('div', { class: 'empty' }, h('h3', {}, 'No sessions yet'), 'A session appears after its first prompt with the plugin installed.') :
    h('div', { class: 'scroll' }, h('table', {}, h('thead', {}, h('tr', {}, ['Session', 'Person', 'Rooms', 'Working on', 'Last active', ''].map((t) => h('th', {}, t)))), h('tbody', {}, list.map((s) => h('tr', {},
      h('td', {}, h('span', { class: `dot ${s.presence}`, title: PRESENCE[s.presence] }), h('b', {}, s.name), h('div', { class: 'note' }, [s.repo, s.branch].filter(Boolean).join(' · '))),
      h('td', {}, s.person ?? h('span', { class: 'note' }, 'No key'), blocked.has(s.install) && h('div', {}, h('span', { class: 'tag warn' }, 'Laptop blocked'))),
      h('td', {}, s.rooms.map((r) => h('div', {}, h('button', { class: 'linkish', onclick: () => { room = r; roomData = null; roomTab = 'messages'; go('rooms'); } }, r)))),
      h('td', {}, cut(s.working_on ?? '', 160), s.blockers && h('div', { class: 'note' }, `Blocked: ${s.blockers}`)), h('td', { class: 'note' }, online(s) ? PRESENCE[s.presence] : ago(s.seen)),
      h('td', { class: 'end' }, h('div', { class: 'row' }, h('button', { class: 'btn small', onclick: () => directs(s) }, 'Direct messages'),
        s.install.length === 24 && !blocked.has(s.install) && h('button', { class: 'btn small bad', onclick: async () => { if (await ask(`Block the laptop of ${s.name}?`, 'Every session from that Claude Code installation is disconnected and cannot come back until you unblock it under People. Reinstalling the plugin gives a new identity; use personal keys and invite-only mode for a firm lock.', 'Block laptop', { bad: true })) act({ do: 'block_install', install: s.install, on: true }, 'Laptop blocked'); } }, 'Block laptop'),
        h('button', { class: 'btn small bad', onclick: async () => { if (await ask(`Delete ${s.name}?`, 'It leaves all its rooms and its unread messages are lost. If that Claude is still open, it starts again as a new session.', 'Delete session', { bad: true })) act({ do: 'delete_session', session: s.id }, `Deleted ${s.name}`); } }, 'Delete'))))))))));
}

// ---- people

function drawPeople() {
  const KEY = 'Shown only once. On each of their laptops: run /plugin configure switchboard@switchboard in Claude Code, enter it as the personal key, then restart Claude Code.';
  const one = (id) => S.sessions.filter((s) => s.person_id === id);
  $('main').replaceChildren(h('div', { class: 'page' },
    h('div', { class: 'row top' }, h('div', {}, h('h2', {}, 'People'), h('span', { class: 'note' }, S.invite_only ? 'This server is invite-only: only people listed here can connect.' : 'This server is open: anyone can connect. A key shows whose sessions are whose, and lets you block one person everywhere.')),
      h('button', { class: 'btn main', onclick: async () => { const name = await ask('Add a person', 'They get one key for all their laptops.', 'Add person', { input: 'Name' }); if (name) { const v = await act({ do: 'add_person', name }); if (v) reveal(`Key for ${name}`, KEY, v.key); } } }, 'Add person')),
    S.people.length ? h('div', { class: 'scroll' }, h('table', {}, h('thead', {}, h('tr', {}, ['Person', 'Sessions', 'Added', ''].map((t) => h('th', {}, t)))), h('tbody', {}, S.people.map((p) => h('tr', {}, h('td', {}, h('b', {}, p.name), ' ', p.blocked && h('span', { class: 'tag warn' }, 'Blocked')),
      h('td', {}, `${one(p.id).length} (${one(p.id).filter(online).length} connected)`), h('td', { class: 'note' }, ago(p.created)),
      h('td', { class: 'end' }, h('div', { class: 'row' }, h('button', { class: 'btn small', onclick: async () => { if (await ask(`Give ${p.name} a new key?`, 'The old key stops working on all their laptops.', 'Make new key')) { const v = await act({ do: 'new_key', person: p.id }); if (v) reveal(`New key for ${p.name}`, KEY, v.key); } } }, 'New key'),
        h('button', { class: `btn small ${p.blocked ? '' : 'bad'}`, onclick: async () => { if (p.blocked || await ask(`Block ${p.name}?`, 'All their sessions are disconnected until you unblock them.', 'Block', { bad: true })) act({ do: 'block_person', person: p.id, on: !p.blocked }, p.blocked ? `Unblocked ${p.name}` : `Blocked ${p.name}`); } }, p.blocked ? 'Unblock' : 'Block'),
        h('button', { class: 'btn small bad', onclick: async () => { if (await ask(`Delete ${p.name}?`, 'Their key stops working.', 'Delete person', { bad: true })) act({ do: 'delete_person', person: p.id }, `Deleted ${p.name}`); } }, 'Delete')))))))) :
      h('div', { class: 'empty' }, h('h3', {}, 'Nobody has a key yet'), 'Add a person to get a key you can send them.'),
    S.blocked.length > 0 && h('section', {}, h('h2', {}, 'Blocked laptops'), h('table', {}, h('tbody', {}, S.blocked.map((i) => h('tr', {}, h('td', {}, S.sessions.filter((s) => s.install === i).map((s) => s.name).join(', ') || `Installation ${i.slice(0, 8)}`), h('td', { class: 'end' }, h('button', { class: 'btn small', onclick: () => act({ do: 'block_install', install: i, on: false }, 'Unblocked') }, 'Unblock')))))))));
}

// ---- start

async function start() {
  const s = await api('state');
  take(s);
  if (!events.length) for (const m of s.recent) { events.push({ ...m, t: 'message' }); }
  frame(); draw(); connect();
}
start().catch(() => { if (!$('.gate')) signIn('The server cannot be reached. Reload to try again.'); });

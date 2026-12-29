const app = document.getElementById('app');
const dark = matchMedia('(prefers-color-scheme: dark)');
// `data` is the latest status, `past` the history. `turn` grows with every page change, so late answers are dropped.
let data = { databases: [] }, past = { backups: [], tests: [], places: [] }, seen = '', timer, turn = 0, shownRows = 25, nav, topbar, page, news, telling = false;

function theme(set) {
  if (set) localStorage.setItem('theme', set);
  const t = localStorage.getItem('theme') || 'system';
  document.documentElement.dataset.theme = t === 'system' ? (dark.matches ? 'dark' : 'light') : t;
  return t;
}
function motion(set) {
  if (set) localStorage.setItem('motion', set);
  const m = localStorage.getItem('motion') || 'on';
  document.documentElement.dataset.motion = m;
  return m;
}
dark.addEventListener('change', () => { theme(); drawTop(); });


// ---- small helpers ----

// Builds elements. Text is always set as text, never as HTML.
function h(tag, props, ...kids) {
  const [name, ...cls] = tag.split('.');
  const e = document.createElement(name || 'div');
  if (cls.length) e.className = cls.join(' ');
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k === 'value' || k === 'checked') e[k] = v;
    else e.setAttribute(k, v === true ? '' : v);
  }
  e.append(...kids.flat(2).filter(k => k != null && k !== false && k !== ''));
  return e;
}
function icon(name, cls = '') {
  const ns = 'http://www.w3.org/2000/svg', s = document.createElementNS(ns, 'svg'), u = document.createElementNS(ns, 'use');
  s.setAttribute('class', 'i ' + cls); s.setAttribute('aria-hidden', 'true');
  u.setAttribute('href', '#i-' + name); s.append(u);
  return s;
}
const problem = (what, next) => ({ what, next });
const oops = e => (e && e.what ? e : problem('Something went wrong on this page.', 'Reload it and try again.'));
const trouble = e => h('.note.bad', { role: 'alert' }, h('b', {}, oops(e).what), h('p', {}, oops(e).next));
const plural = (n, w) => `${n} ${w}${n === 1 ? '' : 's'}`;
function ago(at, now = data.now) {
  const m = Math.max(0, Math.floor((now - at) / 60));
  return m < 1 ? 'just now' : m < 60 ? plural(m, 'minute') + ' ago' : m < 2880 ? plural(Math.floor(m / 60), 'hour') + ' ago' : plural(Math.floor(m / 1440), 'day') + ' ago';
}
const cap = s => s[0].toUpperCase() + s.slice(1);
const brief = at => new Date(at * 1000).toLocaleString([], { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' });
const day = at => new Date(at * 1000).toLocaleString([], { day: 'numeric', month: 'long', hour: '2-digit', minute: '2-digit' });
function soon(at) {
  const d = new Date(at * 1000), days = Math.round((new Date(d).setHours(0, 0, 0, 0) - new Date(data.now * 1000).setHours(0, 0, 0, 0)) / 864e5);
  const time = d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  return (days === 0 ? 'today' : days === 1 ? 'tomorrow' : d.toLocaleDateString([], { weekday: 'long' })) + ' at ' + time;
}

async function api(path, body) {
  let r, v;
  try {
    r = await fetch('/api/' + path, body ? { method: 'POST', headers: { 'X-Dumpsure': '1' }, body: JSON.stringify(body) } : {});
    v = await r.json();
  } catch {
    throw problem('Dumpsure is not answering.', 'Check that it is still running. This page keeps trying.');
  }
  if (r.status === 401) { start(); throw { gone: true }; }
  if (!r.ok) throw v;
  return v;
}

// Runs a button's action once at a time and shows any problem in `spot`.
function act(button, spot, busy, action) {
  return async ev => {
    ev?.preventDefault();
    if (button.getAttribute('aria-disabled') === 'true') return;
    const words = button.textContent;
    button.setAttribute('aria-disabled', 'true'); button.textContent = busy; spot.replaceChildren();
    try { await action(); } catch (e) { if (!e?.gone) { spot.replaceChildren(trouble(e)); spot.scrollIntoView({ block: 'nearest' }); } }
    button.removeAttribute('aria-disabled'); button.textContent = words;
  };
}
let ids = 0;
function field(label, input, hint) {
  input.id = 'f' + ++ids;
  if (hint) input.setAttribute('aria-describedby', input.id + 'h');
  return h('.field', {}, h('label', { for: input.id }, label), input, hint && h('p.soft.small', { id: input.id + 'h' }, hint));
}
const text = (value, more = {}) => h('input', { value: value ?? '', autocomplete: 'off', spellcheck: 'false', ...more });
const secret = (saved, more = {}) => h('input', { type: 'password', autocomplete: 'new-password', placeholder: saved ? 'Saved' : '', ...more });
const pick = (options, value) => { const s = h('select', {}, options.map(([v, t]) => h('option', { value: v }, t))); s.value = value; return s; };
function chips(names, chosen, label, pick) {
  return h('.chips', { role: 'group', 'aria-label': label }, names.map(([v, t]) => h('button', {
    type: 'button', 'aria-pressed': String(v === chosen), onclick: e => {
      for (const x of e.currentTarget.parentNode.children) x.setAttribute('aria-pressed', String(x === e.currentTarget));
      pick(v);
    } }, t)));
}
const more = (title, sub, ...kids) => h('details.card', {}, h('summary', {}, h('.grow', {}, h('h2', {}, title), sub && h('p.soft.small', {}, sub)), icon('next', 'turn')), h('.inside', {}, kids));

theme(); motion();

function toast(words) {
  document.querySelector('.toast')?.remove();
  const t = h('.toast', { role: 'status' }, icon('proven'), words);
  document.body.append(t);
  setTimeout(() => t.remove(), 4000);
}
const to = where => { const next = '#/' + where; if (location.hash === next) route(); else location.hash = next; };
const put = (...kids) => page.replaceChildren(...kids.flat().filter(Boolean));
const back = (where, words) => h('a.back', { href: '#/' + where }, icon('back'), words);
const badge = (kind, words) => h('span.badge.' + kind, {}, icon({ ok: 'proven', bad: 'alert', busy: 'busy', plain: 'saved', off: 'box' }[kind], kind === 'busy' ? 'spin' : ''), words);
const panel = (title, action, ...kids) => h('section.card.panel', {}, h('.head', {}, h('h2', {}, title), h('.grow'), action), ...kids);

// ---- log in ----

async function start() {
  clearTimeout(timer); turn++; nav = null; seen = '';
  let me;
  try { me = await api('me'); } catch (e) {
    app.replaceChildren(h('.login', {}, h('img.mark', { src: '/icon.svg', alt: '' }), h('h1', {}, 'Dumpsure'), trouble(e)));
    timer = setTimeout(start, 3000);
    return;
  }
  if (me.in) return enter();
  const code = text('', { autocapitalize: 'off', placeholder: 'xxxx-xxxx-xxxx', required: true });
  const pass = h('input', { type: 'password', autocomplete: me.setup ? 'new-password' : 'current-password', required: true, minlength: me.setup ? 10 : null });
  const spot = h('div'), go = h('button.main', { type: 'submit' }, me.setup ? 'Get started' : 'Log in');
  app.replaceChildren(h('.login.card', {},
    h('img.mark', { src: '/icon.svg', alt: '' }),
    h('h1', {}, me.setup ? 'Welcome to Dumpsure' : 'Log in to Dumpsure'),
    h('p.soft', {}, me.setup ? 'The setup code is shown where you started Dumpsure.' : 'Backups that are proven to restore.'),
    h('form', { onsubmit: act(go, spot, 'One moment', async () => {
      await api(me.setup ? 'setup' : 'login', me.setup ? { code: code.value, password: pass.value } : { password: pass.value });
      await enter();
    }) }, me.setup && field('Setup code', code), field(me.setup ? 'Choose a password' : 'Password', pass, me.setup && 'At least 10 characters.'), go, spot),
    !me.setup && h('p.soft.small', {}, 'Forgot it? Run "dumpsure reset-password" on the server.')));
  (me.setup ? code : pass).focus();
}

// ---- the frame: side menu and top bar ----

const PAGES = {
  '': ['Overview', 'home', overview], databases: ['Protected', 'proven', databases], backups: ['Backups', 'box', backups], tests: ['Restore tests', 'test', tests],
  schedule: ['Schedule', 'clock', schedule], alerts: ['Alerts', 'bell', alerts], storage: ['Storage', 'disk', storage], settings: ['Settings', 'gear', settings],
};
// Files have no container, so the server puts one of these words in its place.
const FOLDER = 'a folder', VOLUME = 'a Docker volume', isFiles = x => x.container === FOLDER || x.container === VOLUME;
// A folder is known by its last part. Its full path is shown below that.
// Redis is always backed up as a whole, so it goes by its container's name.
const ALL = 'all keys', isRedis = x => x.database === ALL;
const label = x => x.container === FOLDER ? x.database.split('/').pop() : isRedis(x) ? x.container : x.database;
const where = x => x.container === FOLDER ? `Folder ${x.database}` : x.container === VOLUME ? 'Docker volume' : isRedis(x) ? 'Redis, all keys' : x.type ? `${x.type} in ${x.container}` : x.container;
const sign = x => x.container === FOLDER ? 'folder' : x.container === VOLUME ? 'volume' : 'db';
const LIVE = ['', 'databases', 'db', 'backups', 'tests'];
const place = () => { const [name = '', id] = location.hash.replace(/^#\/?/, '').split('/'); return { name, id: Number(id) }; };

async function enter() {
  nav = h('aside', { id: 'menu' }); topbar = h('header.top'); news = h('div.news'); page = h('main', { tabindex: '-1' });
  app.replaceChildren(h('.frame', {}, nav, h('.scrim', { onclick: () => menu(false) }), h('.body', {}, topbar, news, page)));
  menu(false);
  await route();
}
function menu(open) {
  if (!nav) return;
  nav.parentNode.classList.toggle('open', open);
  // On a phone the closed menu must not catch the Tab key.
  nav.inert = !open && matchMedia('(max-width: 860px)').matches;
  document.querySelector('.burger')?.setAttribute('aria-expanded', String(open));
  if (open) nav.querySelector('a')?.focus();
}
addEventListener('keydown', e => { if (e.key === 'Escape' && nav?.parentNode.classList.contains('open')) { menu(false); document.querySelector('.burger')?.focus(); } });
matchMedia('(max-width: 860px)').addEventListener('change', () => menu(false));

function drawNav() {
  const { name } = place(), on = { db: 'databases', add: 'databases', edit: 'databases' }[name] ?? name;
  const bad = data.databases.filter(d => d.problem).length;
  const link = key => {
    const [words, ic] = PAGES[key];
    return h('a', { href: '#/' + key, 'data-key': 'n-' + key, 'aria-current': key === on && 'page', onclick: () => menu(false) }, icon(ic), h('span.grow', {}, words),
      key === 'databases' && (bad ? h('span.count.bad', { title: `${bad} with a problem` }, bad) : data.databases.length > 0 && h('span.count', {}, data.databases.length)),
      key === 'alerts' && data.databases.length > 0 && !data.alerts && h('span.dot', { title: 'Not set up' }));
  };
  nav.replaceChildren(h('a.brand', { href: '#/', onclick: () => menu(false) }, h('img', { src: '/icon.svg', alt: '' }), 'Dumpsure'),
    h('nav', { 'aria-label': 'Main' }, ['', 'databases', 'backups', 'tests'].map(link), h('p', {}, 'Set up'), ['schedule', 'alerts', 'storage', 'settings'].map(link)),
    h('.next', {}, h('span', {}, 'Next backup'), h('b', {}, data.next_backup ? cap(soon(data.next_backup)) : 'Off')),
    h('button.link', { 'data-key': 'n-out', onclick: async () => { try { await api('logout', {}); } catch { /* the login page says why */ } start(); } }, icon('out'), 'Log out'));
}

function drawTop() {
  if (!nav) return;
  const { name, id } = place(), all = data.databases, d = all.find(x => x.id === id), light = document.documentElement.dataset.theme === 'light';
  const words = name === 'db' ? d && label(d) : name === 'add' ? 'Add a backup' : name === 'edit' ? `Change ${d && label(d)}` : PAGES[name]?.[0];
  const busy = all.filter(x => x.step).length, bad = all.filter(x => x.problem).length;
  const pill = !all.length ? null : busy ? badge('busy', 'Working') : bad ? badge('bad', plural(bad, 'problem')) : all.every(x => x.proven) ? badge('ok', 'All proven') : badge('plain', 'Not all proven');
  topbar.replaceChildren(...[
    h('button.bare.icon.burger', { 'data-key': 'menu', 'aria-label': 'Menu', 'aria-controls': 'menu', 'aria-expanded': 'false', onclick: () => menu(true) }, icon('menu')),
    h('h1', {}, words ?? 'Dumpsure'), h('.grow'), pill && h('.pill', { 'aria-live': 'polite' }, pill),
    h('button.bare.icon', { 'data-key': 'theme', 'aria-label': light ? 'Use the dark theme' : 'Use the light theme', title: light ? 'Dark theme' : 'Light theme', onclick: () => { theme(light ? 'dark' : 'light'); drawTop(); if (place().name === 'settings') route(); } }, icon(light ? 'moon' : 'sun')),
    name !== 'add' && h('button' + (all.length ? '' : '.main'), { 'data-key': 'add', 'aria-label': 'Add a backup', onclick: () => to('add') }, icon('plus'), h('span.wide', {}, 'Add backup')),
    all.length > 0 && h('button.main', { 'data-key': 'all', 'aria-label': 'Back up everything now', 'aria-disabled': busy === all.length && 'true', onclick: () => run('backup', all.filter(x => !x.step)) }, icon('saved'), h('span.wide', {}, 'Back up all')),
  ].filter(Boolean));
  document.title = (bad ? `(${bad}) ` : '') + (words ? words + ' · ' : '') + 'Dumpsure';
}

// ---- a newer version ----

const INSTALL = 'curl -fsSL https://saikatnjm.github.io/dumpsure/install.sh | sh', PAGE = 'https://github.com/saikatnjm/dumpsure/releases/latest';
const outside = (words, href) => h('a.under-link', { href, target: '_blank', rel: 'noopener noreferrer' }, words);
function drawNews() {
  const u = data.update, busy = data.databases.some(d => d.step), show = u && (telling || localStorage.getItem('later') !== u.version);
  // Drawn again only when something changed, so a selected command stays selected.
  const key = show ? [u.version, telling, telling && busy].join() : '';
  if (news.dataset.now === key) return;
  news.dataset.now = key;
  if (!show) return news.replaceChildren();
  const open = on => { telling = on; drawNews(); news.querySelector(on ? '[data-key=copy]' : '[data-key=update]')?.focus(); };
  const code = h('code', { tabindex: '0' }, INSTALL);
  news.replaceChildren(h('section.bar' + (telling ? '.open' : ''), { 'aria-label': 'New version' }, icon('new'), h('.grow', {}, h('b', {}, `Dumpsure ${u.version} is out.`), ' ', outside("What's new", PAGE)),
    !telling && h('button.bare', { onclick: () => { localStorage.setItem('later', u.version); drawNews(); page.focus({ preventScroll: true }); } }, 'Later'),
    !telling && h('button.main', { 'data-key': 'update', onclick: () => open(true) }, 'Update now'),
    telling && h('button.bare', { onclick: () => open(false) }, 'Close'),
    telling && h('.how', {},
      u.installed ? [h('p', {}, 'Run this in a terminal on the computer where Dumpsure runs. Your backups and settings stay.'),
        h('.copy', {}, code, h('button.main', { 'data-key': 'copy', onclick: () => copy(code) }, 'Copy')),
        busy ? h('p.red', {}, 'A backup or test is running now. Wait until it is done, because updating would stop it.') : h('p.soft.small', {}, 'This page reloads by itself when the new version is running.')]
      : h('p', {}, 'You started this Dumpsure by hand. ', outside('Download the new version', PAGE), ', then start it in place of this one. Your backups and settings stay.'))));
}
async function copy(code) {
  getSelection().selectAllChildren(code);
  // Browsers offer the clipboard only on safe addresses, so there is an older way too.
  let done = true;
  try { await navigator.clipboard.writeText(code.textContent); } catch { done = document.execCommand('copy'); }
  toast(done ? 'Copied. Paste it in a terminal.' : 'Selected. Press Ctrl+C to copy it.');
}

// Redraws without losing the keyboard position.
function keep(draw) {
  const key = document.activeElement?.dataset?.key, opened = [...page.querySelectorAll('details[open][data-key]')].map(x => x.dataset.key);
  draw();
  for (const k of opened) page.querySelector(`details[data-key="${k}"]`)?.setAttribute('open', '');
  if (key && document.activeElement?.dataset?.key !== key) app.querySelector(`[data-key="${key}"]`)?.focus({ preventScroll: true });
}

async function route() {
  if (!nav) return;
  turn++; seen = ''; shownRows = 25; filter = '';
  await refresh();
  if (!nav) return;
  scrollTo(0, 0);
}
addEventListener('hashchange', route);

async function refresh() {
  clearTimeout(timer);
  const mine = turn, { name, id } = place(), first = seen === '';
  let wait = 15000;
  try {
    const next = await api('status');
    if (mine !== turn) return;
    const now = JSON.stringify([next.databases, next.alerts, next.alert_problem, next.next_backup, Math.floor(next.now / 60), next.update]);
    // Dumpsure was updated, and this page still belongs to the old one. Forms are left alone.
    if (data.version && next.version !== data.version && (telling || LIVE.includes(name))) return location.reload();
    if (now !== seen) {
      const history = await api('activity');
      if (mine !== turn) return;
      data = next; past = history; seen = now;
      const d = data.databases.find(x => x.id === id);
      if (!(name in PAGES) && name !== 'add' && !d) return to(name === 'db' || name === 'edit' ? 'databases' : '');
      const live = LIVE.includes(name);
      keep(() => { drawNav(); drawTop(); drawNews(); if (live) name === 'db' ? database(d) : PAGES[name][2](); });
      // Pages with a form are drawn once, so nothing typed is ever lost.
      if (!live && first) await (name === 'add' ? edit() : name === 'edit' ? edit(d) : PAGES[name][2]());
      if (first && page.contains(document.activeElement) === false && !document.activeElement?.dataset?.key) page.focus({ preventScroll: true });
    }
    document.querySelector('.offline')?.remove();
    if (data.databases.some(x => x.step)) wait = 700;
  } catch (e) {
    if (e?.gone || mine !== turn) return;
    if (!document.querySelector('.offline')) { const n = trouble(e); n.classList.add('offline'); page.prepend(n); }
    if (first) seen = '';
    wait = 3000;
  }
  if (mine === turn) timer = setTimeout(refresh, document.hidden ? 60000 : wait);
}
document.addEventListener('visibilitychange', () => { if (!document.hidden && nav) refresh(); });

async function run(what, list) {
  try {
    for (const d of list) await api(what, { id: d.id });
    if (list.length) toast(`${what === 'test' ? 'Testing' : 'Backing up'} ${list.length === 1 ? label(list[0]) : plural(list.length, 'item')}.`);
  } catch (e) { if (!e?.gone) page.prepend(trouble(e)); return; }
  await refresh();
}

// ---- overview ----

function headline(all) {
  const names = (l, one, many) => l.length === 1 ? one(label(l[0])) : many(l.length);
  const busy = all.filter(d => d.step), bad = all.filter(d => d.problem), none = all.filter(d => !d.good && !d.problem);
  if (busy.length) {
    const testing = busy.every(d => d.testing);
    return ['busy', names(busy, n => `${testing ? 'Testing' : 'Backing up'} ${n}`, n => `Working on ${n} backups`), 'You can close this page. It keeps going.', null];
  }
  if (bad.length) return ['alert', names(bad, n => `${n} needs you`, n => `${n} backups need you`), bad.length === 1 ? bad[0].problem.what : 'Open them below to see what to do.', bad.every(d => d.problem.test) ? 'test' : 'backup'];
  if (none.length) return ['alert', names(none, n => `${n} has no backup yet`, n => `${n} items have no backup yet`), 'Back up now to protect it.', 'backup'];
  const old = Math.min(...all.map(d => d.proven?.at ?? 0));
  if (!old) return ['saved', 'Backed up, not proven yet', 'A test shows that your backups really restore.', 'test'];
  if (data.now - old > 8 * 86400) return ['saved', 'Time for a new restore test', `The last one was ${ago(old)}.`, 'test'];
  return ['proven', 'Your backups restore', `Everything was restored for real and checked ${ago(old)}.`, 'test'];
}

// One mark for each of the last 14 days.
function strip(d) {
  const midnight = new Date(data.now * 1000).setHours(0, 0, 0, 0), days = [];
  const mine = past.backups.filter(b => b.container === d.container && b.database === d.database);
  let good = 0, bad = 0;
  for (let i = 13; i >= 0; i--) {
    const from = new Date(midnight), end = new Date(midnight);
    from.setDate(from.getDate() - i); end.setDate(end.getDate() - i + 1);
    const day = mine.filter(b => b.at * 1000 >= from && b.at * 1000 < end), ok = day.some(b => b.status === 'ok'), failed = !ok && day.some(b => b.status !== 'running');
    good += ok; bad += failed;
    days.push(h('i' + (ok ? '.ok' : failed ? '.bad' : ''), { title: `${from.toLocaleDateString([], { day: 'numeric', month: 'long' })}: ${ok ? 'backed up' : failed ? 'failed' : 'no backup'}` }));
  }
  return h('.strip', { role: 'img', 'aria-label': `Last 14 days: ${plural(good, 'day')} backed up, ${plural(bad, 'day')} failed` }, days);
}
const state = d => d.step ? badge('busy', d.step) : d.problem ? badge('bad', 'Needs you') : d.proven ? badge('ok', `Proven ${ago(d.proven.at)}`) : d.good ? badge('plain', 'Not proven yet') : badge('off', 'No backup yet');
const byProblem = () => [...data.databases].sort((a, b) => !!b.problem - !!a.problem);

function overview() {
  const all = byProblem();
  if (!all.length) {
    const step = (n, title, words) => h('.step', {}, h('span.num', {}, n), h('div', {}, h('b', {}, title), h('p.soft.small', {}, words)));
    return put(h('.card.welcome', {}, icon('proven'), h('h2', {}, 'Make your first backup'), h('p.soft', {}, 'It takes about a minute.'),
      h('.steps', {}, step(1, 'Pick it', 'A database in Docker, a Docker volume or a folder.'), step(2, 'Back it up', 'Then every day by itself.'), step(3, 'Prove it', 'Restored for real, every row and file checked.')),
      h('button.main.big', { 'data-key': 'go', onclick: () => to('add') }, icon('plus'), 'Add a backup')));
  }
  const [ic, title, sub, next] = headline(all), latest = Math.max(0, ...all.map(d => d.good?.at ?? 0)), proven = Math.max(0, ...all.map(d => d.proven?.at ?? 0));
  const count = past.places.reduce((n, p) => n + p.count, 0);
  const tile = (where, icn, label, value, note) => h('a.card.tile', { href: '#/' + where, 'data-key': 't-' + where }, h('span.chip', {}, icon(icn)), h('span.soft.small', {}, label), h('b', {}, value), h('span.soft.small', {}, note));
  put(
    h('.hero' + (ic === 'alert' ? '.bad' : ''), {}, h('span.halo', {}, icon(ic, ic === 'busy' ? 'spin' : '')), h('.grow', { 'aria-live': 'polite' }, h('h2', {}, title), h('p', {}, sub)),
      next && h('button', { 'data-key': 'go', onclick: () => run(next, next === 'test' ? all.filter(d => d.good) : all.filter(d => d.problem || !d.good)) }, { test: 'Test now', backup: 'Back up now' }[next])),
    notes(),
    h('.tiles', {},
      tile('databases', 'proven', 'Protected', all.length, all.some(d => d.problem) ? plural(all.filter(d => d.problem).length, 'problem') : all.some(d => !d.good) ? 'Not all backed up' : 'All backed up'),
      tile('backups', 'box', 'Last backup', latest ? cap(ago(latest)) : 'None yet', plural(count, 'backup') + ' kept'),
      tile('tests', 'test', 'Last proof', proven ? cap(ago(proven)) : 'None yet', data.next_test ? `Next ${soon(data.next_test)}` : 'Automatic tests are off'),
      tile('storage', 'disk', 'Space used', past.used, plural(past.places.length, 'place'))),
    h('.cols', {},
      panel('Protected', h('span.soft.small', {}, 'Last 14 days'), h('.rows', {}, all.map(d => h('a.row', { href: '#/db/' + d.id, 'data-key': 'd' + d.id }, h('.grow', {}, h('b', {}, label(d)), h('span.sub', {}, `${where(d)} · ${d.good ? 'backed up ' + ago(d.good.at) : 'no backup yet'}`)), strip(d), state(d))))),
      panel('Recent activity', null, activity(7))));
}
const notes = () => [
  data.alert_problem && h('.note.bad', { role: 'alert' }, h('b', {}, 'An alert could not be sent.'), h('p', {}, `${data.alert_problem.what} ${data.alert_problem.next}`)),
  !data.alerts && h('.note.quiet', {}, icon('bell', 'tint'), h('.grow', {}, 'Nobody is told when a backup fails.'), h('button', { 'data-key': 'al', onclick: () => to('alerts') }, 'Set up alerts')),
];

function activity(n) {
  const all = [...past.backups.filter(b => b.status !== 'running').map(b => ({ ...b, kind: 'backup' })), ...past.tests.map(t => ({ ...t, kind: 'test' }))].sort((a, b) => b.at - a.at).slice(0, n);
  if (!all.length) return h('p.empty', {}, 'Nothing has happened yet.');
  const words = e => e.kind === 'test' ? (e.status === 'ok' ? 'proven to restore' : e.status === 'failed' ? 'failed its restore test' : 'test was interrupted') : e.status === 'ok' ? 'backed up' : e.status === 'failed' ? 'was not backed up' : 'backup was interrupted';
  return h('.feed', {}, all.map(e => h('.event' + (e.status === 'ok' ? '' : '.bad'), {}, icon(e.status !== 'ok' ? 'alert' : e.kind === 'test' ? 'proven' : 'saved'), h('.grow', {}, h('span', {}, h('b', {}, label(e)), ' ' + words(e)), h('span.sub', {}, ago(e.at))))));
}

// ---- databases ----

function databases() {
  if (!data.databases.length) return overview();
  put(h('.grid', {}, byProblem().map(d => h('section.card.db' + (d.problem ? '.bad' : ''), {},
    h('a.title', { href: '#/db/' + d.id, 'data-key': 'd' + d.id }, h('span.chip', {}, icon(sign(d))), h('.grow', {}, h('b', {}, label(d)), h('span.sub', {}, where(d))), icon('next', 'faint')),
    state(d), d.problem && !d.step && h('p.small.red', {}, d.problem.what), strip(d),
    h('p.soft.small', {}, d.good ? `Backed up ${ago(d.good.at)}: ${isFiles(d) ? d.good.tables : d.good.rows}, ${d.good.size}` : 'No backup yet'),
    h('.acts', {}, h('button', { 'data-key': 'b' + d.id, 'aria-disabled': d.step && 'true', onclick: () => d.step || run('backup', [d]) }, 'Back up'),
      d.good && h('button', { 'data-key': 't' + d.id, 'aria-disabled': d.step && 'true', onclick: () => d.step || run('test', [d]) }, 'Test')))),
  h('button.card.new', { 'data-key': 'new', onclick: () => to('add') }, icon('plus'), 'Add a backup')));
}

function database(d) {
  const g = d.good, mine = past.backups.filter(b => b.container === d.container && b.database === d.database), kept = mine.filter(b => b.status === 'ok' && !b.removed);
  const line = (label, value) => h('.line', {}, h('dt', {}, label), h('dd', {}, value));
  put(back('databases', 'Protected'),
    h('.hero.slim' + (d.problem ? '.bad' : ''), {}, h('span.halo', {}, icon(d.step ? 'busy' : d.problem ? 'alert' : d.proven ? 'proven' : sign(d), d.step ? 'spin' : '')),
      h('.grow', { 'aria-live': 'polite' }, h('h2', {}, d.step ?? (d.problem ? d.problem.what : d.proven ? 'This backup restores' : g ? 'Backed up, not proven yet' : 'No backup yet')),
        h('p', {}, d.step ? 'You can close this page. It keeps going.' : d.problem ? d.problem.next : d.proven ? d.proven.note : g ? 'Test it to be sure that it restores.' : 'Back up now to protect it.')),
      !d.step && h('.acts', {}, g && h('button', { 'data-key': 't', onclick: () => run('test', [d]) }, 'Test now'), h('button', { 'data-key': 'b', onclick: () => run('backup', [d]) }, 'Back up now'))),
    d.warning && !d.problem && !d.step && h('.note.warn', {}, d.warning),
    h('.cols', {},
      h('div', {}, panel('Backups', h('span.soft.small', {}, `${kept.length} kept`), table(mine.filter(b => b.status !== 'running' && !b.removed), false)),
        kept.length > 0 && steps(d, kept.find(b => b.tested) ?? kept.find(b => b.tested == null) ?? kept[0], g?.version ?? past.versions[d.id])),
      panel('Details', h('a.button', { href: '#/edit/' + d.id, 'data-key': 'e' }, icon('edit'), 'Change'), h('dl', {},
        line('Type', isFiles(d) ? (d.container === FOLDER ? 'Folder' : 'Docker volume') : d.type), d.container === FOLDER && line('Path', d.database), !isFiles(d) && line('Runs in', d.container), d.type === 'MongoDB' && line('Good to know', 'MongoDB is copied one collection at a time, so they can be moments apart.'),
        g && line(g.doubt ? 'Last backup' : 'Last good backup', ago(g.at) + (g.doubt ? ', not proven' : '')),
        g && line('Holds', `${g.tables}, ${g.rows} (${g.size} saved)`),
        line('Restore test', d.proven ? `Passed ${ago(d.proven.at)}` + (d.proven.latest ? '' : `, on the backup from ${day(d.proven.backup_at)}`) : g?.doubt ? 'Failed' : 'Not yet'),
        d.safe && line('Last proven backup', day(d.safe.backup_at)),
        line('Kept in', d.folder),
        !isFiles(d) && !isRedis(d) && line('Fresh data check', d.fresh ? `${d.fresh.table}: ${d.fresh.column}` : 'Off')), h('p.soft.small', {}, 'Last 14 days'), strip(d))));
}

// Commands that need only Docker, not Dumpsure.
function steps(d, b, version) {
  if (isFiles(d)) return fileSteps(d, b);
  if (b.type === 'MongoDB' || b.type === 'Redis') return otherSteps(d, b, version);
  const q = s => `'${s.replaceAll("'", "'\\''")}'`, pg = b.type === 'PostgreSQL', maria = b.type === 'MariaDB', client = maria ? 'mariadb' : 'mysql', own = d.database === 'postgres' ? '' : '-C ';
  const image = pg ? 'postgres:' + (parseInt(version) || 17) : `${client}:${/^\d+\.\d+/.exec(version) ?? 'latest'}`;
  const step = (words, code) => h('li', {}, words, h('code', { tabindex: '0' }, code));
  const box = more('Restore it yourself', 'Works without Dumpsure', h('ol', {},
    step('Download the backup and check that it is whole. This prints OK:', `echo ${q(b.sha256 + '  ' + b.name)} | sha256sum -c`),
    step('Start an empty database. Pick your own password:', `docker run -d --name restored -e ${pg ? 'POSTGRES' : client.toUpperCase() + '_ROOT'}_PASSWORD=change-me ${image}`),
    pg ? step('Wait ten seconds, then put the backup in:', `docker exec -i restored pg_restore -U postgres ${own}-d postgres --no-owner --no-privileges < ${q(b.name)}`)
      : step('Wait 30 seconds, then put the backup in:', `gunzip < ${q(b.name)} | docker exec -i restored ${client} -uroot -pchange-me`),
    pg ? step('Look inside:', `docker exec -it restored psql -U postgres -d ${q(d.database)}`)
      : step('Look inside:', `docker exec -it restored ${client} -uroot -pchange-me ${q(d.database)}`)),
    h('p.soft.small', {}, pg ? 'Database users and their passwords are not part of a backup, so create those again. If step 3 names a missing role, add it with "create role". If you use extensions, start your own database image in step 2.'
      : 'Database users and their passwords are not part of a backup, so create those again. Always restore into an empty server: the backup replaces tables that have the same names.'));
  box.dataset.key = 'steps';
  return box;
}

function otherSteps(d, b, version) {
  const q = s => `'${s.replaceAll("'", "'\\''")}'`, mongo = b.type === 'MongoDB', number = /^\d+\.\d+/.exec(version) ?? 'latest';
  const server = (/Valkey/.test(version) ? 'valkey/valkey:' : 'redis:') + number;
  const step = (words, code) => h('li', {}, words, h('code', { tabindex: '0' }, code));
  const box = more('Restore it yourself', 'Works without Dumpsure', h('ol', {},
    step('Download the backup and check that it is whole. This prints OK:', `echo ${q(b.sha256 + '  ' + b.name)} | sha256sum -c`),
    mongo ? step('Start an empty database:', `docker run -d --name restored mongo:${number}`) : step('Put the backup in a new volume:', `docker run --rm -i -v restored:/data ${server} sh -c 'gunzip > /data/dump.rdb' < ${q(b.name)}`),
    mongo ? step('Wait ten seconds, then put the backup in:', `gunzip < ${q(b.name)} | docker exec -i restored mongorestore --archive`) : step('Start Redis on it. It reads the backup by itself:', `docker run -d --name restored -v restored:/data ${server}`),
    mongo ? step('Look inside:', `docker exec -it restored mongosh ${q(d.database)}`) : step('Look inside:', 'docker exec -it restored redis-cli info keyspace')),
    h('p.soft.small', {}, mongo ? 'Database users and their passwords are not part of a backup, so create those again. Always restore into an empty server.'
      : 'Passwords and users are not part of a backup, so set those again. Keys that had an end time disappear when that time has passed. If your Redis uses an append-only file, switch it on again only after the first start.'));
  box.dataset.key = 'steps';
  return box;
}
function fileSteps(d, b) {
  const q = s => `'${s.replaceAll("'", "'\\''")}'`, volume = d.container === VOLUME;
  const step = (words, ...code) => h('li', {}, words, code.map(c => h('code', { tabindex: '0' }, c)));
  const box = more('Restore it yourself', 'Works without Dumpsure', h('ol', {},
    step('Download the backup and check that it is whole. This prints OK:', `echo ${q(b.sha256 + '  ' + b.name)} | sha256sum -c`),
    step(volume ? 'Make a new, empty volume:' : 'Make a new, empty folder:', volume ? 'docker volume create restored' : 'mkdir restored'),
    step('Put the files in:', volume ? `docker run --rm -i -v restored:/data alpine tar xz -C /data < ${q(b.name)}` : `sudo tar xpzf ${q(b.name)} -C restored`),
    step('Look inside:', volume ? 'docker run --rm -v restored:/data alpine ls -la /data' : 'ls -la restored')),
    h('p.soft.small', {}, volume ? 'Then use the new volume in your container, in place of the old one.' : 'With "sudo", every file keeps its owner. Move the files to their old place once you have looked at them.'));
  box.dataset.key = 'steps';
  return box;
}

// ---- backups and restore tests ----

const more25 = (list, draw) => list.length > shownRows && h('button.more', { 'data-key': 'more', onclick: () => { shownRows += 50; keep(draw); } }, `Show more (${list.length - shownRows} left)`);
const cell = (label, ...kids) => h('td', { 'data-label': label }, h('div', {}, kids));
const grid = (names, rows) => h('.scroll', {}, h('table', {}, h('thead', {}, h('tr', {}, names.map(n => h('th', { scope: 'col' }, n)))), h('tbody', {}, rows)));
const verdict = b => b.status === 'failed' ? badge('bad', 'Failed') : b.status === 'interrupted' ? badge('bad', 'Interrupted') : b.status === 'running' ? badge('busy', 'Running')
  : b.removed ? badge('off', 'Removed, old') : !b.there ? badge('bad', 'File is gone') : b.tested === true ? badge('ok', 'Proven') : b.tested === false ? badge('bad', 'Failed its test') : badge('plain', 'Not tested');

function table(list, named = true) {
  if (!list.length) return h('p.empty', {}, 'No backups yet.');
  return [grid(['When', named && 'Name', 'State', 'Size', ''].filter(x => x !== false), list.slice(0, shownRows).map(b => h('tr', {},
    cell('When', brief(b.at)), named && cell('Name', h('b', {}, label(b)), h('span.sub', {}, where(b))),
    cell('State', verdict(b), b.what && h('span.sub', {}, b.what)), cell('Size', b.status === 'ok' ? [b.size, h('span.sub', {}, b.rows)] : '–'),
    cell('', b.status === 'ok' && !b.removed && b.there && h('a.button', { href: '/api/download/' + b.id, download: b.name, title: 'Download', 'aria-label': `Download ${label(b)} from ${day(b.at)}` }, icon('down'), h('span.wide', {}, 'Download')))))),
    more25(list, () => (place().name === 'db' ? database(data.databases.find(d => d.id === place().id)) : backups()))];
}

let filter = '';
function choose(list, draw) {
  const names = [...new Set(list.map(b => JSON.stringify([b.database, b.container])))].sort();
  if (!names.includes(filter)) filter = '';
  if (names.length < 2) return null;
  const s = pick([['', 'Everything'], ...names.map(n => { const [database, container] = JSON.parse(n); return [n, isFiles({ container }) ? database : isRedis({ database }) ? container : `${database} in ${container}`]; })], filter);
  s.setAttribute('aria-label', 'Show'); s.dataset.key = 'filter';
  s.addEventListener('change', () => { filter = s.value; shownRows = 25; keep(draw); });
  return s;
}
const chosen = list => filter ? list.filter(b => JSON.stringify([b.database, b.container]) === filter) : list;

function backups() {
  const pickOne = choose(past.backups, backups);
  put(panel('All backups', pickOne, table(chosen(past.backups))));
}
function tests() {
  const pickOne = choose(past.tests, tests), list = chosen(past.tests), can = data.databases.filter(d => d.good && !d.step);
  put(h('.note.quiet', {}, icon('proven', 'tint'), h('.grow', {}, 'A test restores the stored backup into a temporary place, then compares every table, key count or file.'), can.length > 0 && h('button', { 'data-key': 'ta', onclick: () => run('test', can) }, 'Test all now')),
    panel('All restore tests', pickOne, !list.length ? h('p.empty', {}, 'No tests yet.') : [grid(['When', 'Name', 'Result', 'Took'], list.slice(0, shownRows).map(t => h('tr', {},
      cell('When', brief(t.at)), cell('Name', h('b', {}, label(t)), h('span.sub', {}, `backup from ${brief(t.backup_at)}`)),
      cell('Result', t.status === 'ok' ? badge('ok', 'Restores') : badge('bad', t.status === 'failed' ? 'Failed' : 'Interrupted'), h('span.sub', {}, t.note ?? t.what)), cell('Took', t.took)))), more25(list, tests)]));
}

// ---- add or change a backup ----

async function edit(d) {
  if (d && !data.databases.includes(d)) return to('databases');
  let container = d?.container, name = d?.database, dates, hours;
  const known = data.databases, files = d && isFiles(d);
  let type = !d ? 'db' : sign(d), volume = null, all = null;
  const path = text('', { placeholder: '/srv/website' }), what = h('div');
  const leave = d ? 'db/' + d.id : 'databases';
  let place = d?.folder.startsWith('s3://') ? 'bucket' : 'folder', bucket = null;
  const folder = text(place === 'folder' ? d?.folder : ''), user = text(d?.user, { placeholder: 'The usual one' }), pass = secret(d);
  const spot = h('div'), found = h('div'), dbs = h('div'), whereBox = h('div'), save = h('button.main', { type: 'button' }, d ? 'Save' : 'Save and back up');
  const login = more('Database login', 'Only if it asks for a password', h('.two', {}, field('User', user), field('Password', pass)),
    !d && h('button', { type: 'button', onclick: () => look() }, 'Try again'));

  async function look() {
    const mine = container; name = null; spot.replaceChildren();
    if (!mine) return;
    dbs.replaceChildren(h('p.soft', {}, 'Looking inside'));
    try {
      const r = await api('find', { container: mine, user: user.value || null, password: pass.value || null });
      if (mine !== container) return;
      const names = r.databases.filter(n => !known.some(x => x.container === mine && x.database === n));
      // "postgres" is usually empty, so it goes last and is never picked for you.
      names.sort((a, b) => (a === 'postgres') - (b === 'postgres'));
      if (names.length && names[0] !== 'postgres' && names.filter(n => n !== 'postgres').length === 1) name = names[0];
      dbs.replaceChildren(names.length ? h('div', {}, h('h2', {}, names[0] === ALL ? 'What is in it?' : 'Which database?'), chips(names.map(n => [n, n === ALL ? 'All keys' : n]), name, 'Databases', n => { name = n; }))
        : h('p.soft', {}, r.databases.length ? 'Every database in here is already protected.' : 'There is no data in here yet.'));
    } catch (e) {
      if (e?.gone || mine !== container) return;
      if (/user name or password/.test(e?.what || '')) login.open = true;
      dbs.replaceChildren(trouble(e));
    }
  }

  function drawWhere(url, first) {
    const form = bucketForm(null, async path => { bucket = path; drawWhere(path); });
    const body = h('div');
    const draw = () => body.replaceChildren(place === 'folder' ? field('Folder', folder, 'A different disk is safer than the one your data is on.')
      : bucket ? h('p.soft.name', {}, bucket) : form);
    whereBox.replaceChildren(h('h2', {}, 'Keep backups in'), chips([['folder', 'A folder here'], ['bucket', 'An S3 bucket']], place, 'Place', v => { place = v; draw(); }), body);
    if (url) bucket = url;
    if (first) folder.value ||= first;
    draw();
  }

  const fresh = !d || files || isRedis(d) ? null : more('Check for fresh data', d.fresh ? `${d.fresh.table}: ${d.fresh.column}` : 'Optional', h('p.soft.small', {}, 'A backup can restore perfectly and still hold old data. Pick a date that changes often, like when an order was made.'));
  fresh?.addEventListener('toggle', async () => {
    if (!fresh.open || dates) return;
    const wait = h('p.soft', {}, 'Looking for dates'), key = (s, t, c) => JSON.stringify({ schema: s, table: t, column: c });
    fresh.lastChild.append(wait);
    try {
      const { columns } = await api('columns', { id: d.id }), f = d.fresh, now = f ? key(f.schema, f.table, f.column) : '';
      const list = columns.map(([s, t, c]) => [key(s, t, c), `${!s || s === 'public' ? '' : s + '.'}${t}: ${c}`]);
      if (now && !list.some(x => x[0] === now)) list.push([now, `${f.table}: ${f.column} (not found any more)`]);
      if (!list.length) { wait.textContent = 'This database has no dates to check.'; return; }
      dates = pick([['', 'Do not check'], ...list], now);
      hours = pick([[24, '1 day old'], [72, '3 days old'], [168, '1 week old'], [720, '30 days old']], f?.hours ?? 24);
      wait.replaceWith(h('.two', {}, field('Date to look at', dates), field('At most', hours)));
    } catch (e) { if (!e?.gone) wait.replaceWith(trouble(e)); }
  }, { once: false });

  save.addEventListener('click', act(save, spot, 'Checking', async () => {
    let from = container, item = name;
    if (!d && type === 'volume') {
      if (!volume) throw problem('No volume is picked.', 'Pick the one to back up.');
      [from, item] = [VOLUME, volume];
    } else if (!d && type === 'folder') {
      if (!path.value.trim()) throw problem('No folder is filled in.', 'Type its full path, like /srv/website.');
      [from, item] = [FOLDER, path.value.trim()];
    } else if (!from) throw problem('No container is picked.', 'Pick the one your database runs in.');
    if (!item) throw problem('No database is picked.', 'Pick the one to back up.');
    if (place === 'bucket' && !bucket) throw problem('The bucket is not connected yet.', 'Fill it in and press Connect.');
    const r = await api('databases', { container: from, database: item, folder: place === 'bucket' ? 'bucket' : folder.value, ...(from === container && !files ? { user: user.value || null, password: pass.value || null } : {}) });
    if (d && dates) await api('fresh', { id: d.id, fresh: dates.value ? { ...JSON.parse(dates.value), hours: Number(hours.value) } : null });
    if (!d) await api('backup', { id: r.id });
    toast(d ? 'Saved.' : `Backing up ${item === ALL ? from : item}.`);
    to(d ? leave : '');
  }));

  let sure = false;
  const remove = d && h('button.bare', { type: 'button', onclick: async () => {
    if (!sure) { sure = true; remove.textContent = 'Sure? Your backup files stay.'; return; }
    try { await api('databases/remove', { id: d.id }); toast(`${label(d)} is no longer backed up.`); to('databases'); } catch (e) { if (!e?.gone) spot.replaceChildren(trouble(e)); }
  } }, 'Stop backing up');

  const database = h('.card.gap', {}, h('div', {}, h('h2', {}, 'Where does it run?'), found), dbs);
  function volumes() {
    if (!all) return h('p.soft', {}, 'Looking for volumes');
    const free = all.filter(v => !v.database && !known.some(x => x.container === VOLUME && x.database === v.name)), dbs = all.filter(v => v.database).length;
    const words = v => v.used_by.length ? `${v.name} (${v.used_by.join(', ')})` : v.name;
    const list = free.length > 6 ? pick([['', 'Pick one'], ...free.map(v => [v.name, words(v)])], volume ?? '') : chips(free.map(v => [v.name, words(v)]), volume, 'Volumes', v => { volume = v; });
    if (free.length > 6) { list.setAttribute('aria-label', 'Volume'); list.addEventListener('change', () => { volume = list.value; }); }
    return h('.pick', {}, h('h2', {}, 'Which volume?'), free.length ? list : h('p.soft', {}, all.length ? 'Every volume here is already protected, or holds a database.' : 'There is no named Docker volume on this computer.'),
      dbs > 0 && h('p.soft.small', {}, `${dbs === 1 ? '1 volume is' : dbs + ' volumes are'} left out, because a running database keeps its data there. Add the database instead.`));
  }
  function drawWhat() {
    login.hidden = !!files || type !== 'db';
    what.replaceChildren(type === 'db' ? database : h('.card.gap', {}, type === 'volume' ? volumes()
      : field('Which folder?', path, 'Its full path on this computer. Everything inside is backed up.')));
    if (type !== 'db') spot.replaceChildren();
  }
  put(h('.narrow', {}, back(leave, d ? label(d) : 'Protected'),
    !d && h('.card.gap', {}, h('div', {}, h('h2', {}, 'What do you want to back up?'), chips([['db', 'A database'], ['volume', 'A Docker volume'], ['folder', 'A folder']], type, 'Type', v => { type = v; drawWhat(); }))),
    !d && what, h('.card.gap', {}, whereBox), login, fresh, spot, h('.bar', {}, save, h('.grow'), remove)));
  const mine = turn;
  drawWhat(); drawWhere();
  if (!d) found.replaceChildren(h('p.soft', {}, 'Looking for databases'));
  try {
    const r = await api('containers');
    if (mine !== turn) return;
    drawWhere(r.bucket, r.folder);
    if (d) return;
    all = r.volumes;
    if (type === 'volume') drawWhat();
    if (r.containers.length === 1) container = r.containers[0].name;
    found.replaceChildren(r.containers.length ? chips(r.containers.map(c => [c.name, `${c.name} (${c.type})`]), container, 'Containers', n => { container = n; look(); })
      : trouble(problem('No running database container was found.', 'Dumpsure knows PostgreSQL, MySQL, MariaDB, MongoDB and Redis. Start yours, then open this page again. You can also back up a volume or a folder.')));
    look();
  } catch (e) { if (!e?.gone && mine === turn) (d ? spot : found).replaceChildren(trouble(e)); }
}

function bucketForm(b, done) {
  const f = {
    endpoint: text(b?.endpoint, { placeholder: 'https://s3.example.com' }), region: text(b?.region, { placeholder: 'us-east-1' }), bucket: text(b?.bucket),
    prefix: text(b?.prefix, { placeholder: 'Optional' }), key: text(b?.key), secret: secret(b),
  };
  const spot = h('div'), go = h('button', { type: 'button' }, b ? 'Save' : 'Connect');
  go.addEventListener('click', act(go, spot, 'Checking', async () => {
    const r = await api('settings/bucket', Object.fromEntries(Object.entries(f).map(([k, e]) => [k, e.value])));
    await done(r.path);
  }));
  return h('.gap', {}, field('Address', f.endpoint, 'From your provider. Leave empty for Amazon.'), h('.two', {}, field('Bucket', f.bucket), field('Region', f.region)),
    h('.two', {}, field('Access key', f.key), field('Secret key', f.secret)), field('Folder in the bucket', f.prefix), spot, h('div', {}, go));
}

// ---- set up ----

const DAYS = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];
const clock = m => `${String(Math.floor(m / 60)).padStart(2, '0')}:${String(m % 60).padStart(2, '0')}`;
const said = m => new Date(2026, 0, 1, Math.floor(m / 60), m % 60).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
const minutes = t => { const [a, b] = t.split(':').map(Number); return a * 60 + b; };

const spotted = (button, words, action) => { const spot = h('div'); button.addEventListener('click', act(button, spot, words, action)); return spot; };

async function schedule() {
  const { plan: p } = await api('settings');
  const num = (v, min) => h('input', { type: 'number', min, value: v, inputmode: 'numeric' }), time = v => h('input', { type: 'time', value: clock(v), required: true });
  const on = h('input', { type: 'checkbox', role: 'switch', checked: p.on }), at = time(p.backup_at), dayOf = pick(DAYS.map((d, i) => [i, d]), p.test_day), testAt = time(p.test_at);
  const keepers = [num(p.daily, 1), num(p.weekly, 0), num(p.monthly, 0)], save = h('button.main', { type: 'button' }, 'Save');
  const spot = spotted(save, 'Saving', async () => {
    if (!at.value || !testAt.value) throw problem('A time is missing.', 'Fill in both times.');
    const [daily, weekly, monthly] = keepers.map(k => Number(k.value));
    if (![daily, weekly, monthly].every(n => Number.isInteger(n) && n >= 0)) throw problem('The numbers to keep are not right.', 'Use whole numbers, like 7, 4 and 6.');
    await api('settings/plan', { on: on.checked, backup_at: minutes(at.value), test_day: Number(dayOf.value), test_at: minutes(testAt.value), daily, weekly, monthly });
    toast('Schedule saved.'); await route();
  });
  put(h('.narrow', {},
    h('label.card.switch', {}, icon('clock', 'tint'), h('.grow', {}, h('b', {}, 'Automatic backups'), h('span.sub', {}, p.on ? `Next one ${soon(data.next_backup)}` : 'Off. Nothing runs by itself.')), on),
    h('.card.gap', {}, h('h2', {}, 'Back up'), field('Every day at', at)),
    h('.card.gap', {}, h('h2', {}, 'Restore test'), h('.two', {}, field('Every', dayOf), field('At', testAt)), p.on && h('p.soft.small', {}, `Next one ${soon(data.next_test)}.`)),
    h('.card.gap', {}, h('h2', {}, 'Keep'), h('.three', {}, field('Days', keepers[0]), field('Weeks', keepers[1]), field('Months', keepers[2])),
      h('p.soft.small', {}, 'Keeps the newest backup of each day, week and month, and all from the last 24 hours. Nothing is removed until a restore test has passed, and your last proven backup always stays.')),
    spot, h('.bar', {}, save)));
}

async function alerts() {
  const s = await api('settings'), a = s.alerts;
  const email = text(a.email, { type: 'email', placeholder: 'you@example.com' }), host = text(a.host, { placeholder: 'smtp.example.com' }), port = h('input', { type: 'number', value: a.port || 587, inputmode: 'numeric' });
  const user = text(a.user), pass = secret(s.smtp), from = text(a.from, { placeholder: 'Same as the user' }), save = h('button.main', { type: 'button' }, 'Save and send a test');
  const server = h('.gap', {}, h('.two', {}, field('Mail server', host), field('Port', port)), h('.two', {}, field('User', user), field('Password', pass)), field('Sent from', from));
  const need = () => { server.hidden = !email.value.trim(); };
  email.addEventListener('input', need); need();
  // An empty saved address means "unchanged". Clearing it needs its own button.
  const url = (shown, label) => {
    const input = h('input', { type: 'url', autocomplete: 'off', placeholder: shown ? `Saved (${shown})` : 'https://' }), box = field(label, input);
    let clear = false;
    if (shown) box.append(h('button.bare.tight', { type: 'button', onclick: e => { clear = true; input.placeholder = 'Removed when you save'; e.currentTarget.remove(); } }, 'Remove'));
    return { box, value: () => input.value.trim() || (clear ? '' : null) };
  };
  const hook = url(a.webhook, 'Webhook address'), ping = url(a.ping, 'Monitor address');
  const spot = spotted(save, 'Sending', async () => {
    if (port.value && !(port.value > 0 && port.value < 65536)) throw problem('That port is not possible.', 'The usual ones are 587 and 465.');
    await api('settings/alerts', { email: email.value, from: from.value, host: host.value, port: Number(port.value) || 0, user: user.value, password: pass.value || null, webhook_url: hook.value(), ping_url: ping.value() });
    const now = (await api('settings')).alerts, any = now.email || now.webhook;
    if (any) await api('settings/alerts/test', {});
    toast(any ? 'Saved. Check that the test alert arrives.' : 'Saved. Alerts are off.'); await route();
  });
  const section = (ic, title, words, ...kids) => h('.card.gap', {}, h('.with', {}, h('span.chip', {}, icon(ic)), h('.grow', {}, h('h2', {}, title), h('p.soft.small', {}, words))), ...kids);
  put(h('.narrow', {}, data.alert_problem && notes()[0],
    section('bell', 'Email', 'Told when a backup or test fails or is missed.', field('Send to', email), server),
    section('next', 'Webhook', 'Gets a small JSON message, for chat apps and scripts.', hook.box),
    section('proven', 'Outside monitor', 'If this computer dies, it cannot warn you. A free monitor such as healthchecks.io can: Dumpsure calls it after each good backup.', ping.box),
    spot, h('.bar', {}, save)));
}

async function storage() {
  const s = await api('settings');
  put(h('.narrow', {},
    panel('In use', h('span.soft.small', {}, past.used), past.places.length ? h('.rows', {}, past.places.map(p => h('.row', {}, icon('disk', 'tint'), h('.grow', {}, h('span.name', {}, p.place), h('span.sub', {}, plural(p.count, 'backup'))), h('b', {}, p.size)))) : h('p.empty', {}, 'No backups yet.')),
    h('.note.quiet', {}, icon('edit', 'tint'), h('.grow', {}, 'To keep a backup in another place, open it and press Change.')),
    h('.card.gap', {}, h('.with', {}, h('span.chip', {}, icon('disk')), h('.grow', {}, h('h2', {}, 'S3 bucket'), h('p.soft.small', {}, s.bucket ? `Connected to ${s.bucket.bucket}` : 'Works with Amazon and any S3-compatible storage.'))),
      bucketForm(s.bucket, async () => { toast('Bucket connected.'); await route(); }))));
}

async function settings() {
  const s = await api('settings');
  const link = (ic, words, href) => h('a.button', { href, target: '_blank', rel: 'noopener noreferrer' }, icon(ic), words);
  const line = (title, words, control) => h('.setting', {}, h('.grow', {}, h('b', {}, title), h('span.sub', {}, words)), control);
  const updates = chips([[true, 'On'], [false, 'Off']], s.updates, 'Look for new versions', async on => {
    try { await api('settings/updates', { on }); await route(); app.querySelector(`[aria-label="Look for new versions"] [aria-pressed=true]`)?.focus({ preventScroll: true }); } catch (e) { if (!e?.gone) page.prepend(trouble(e)); }
  });
  put(h('.narrow', {},
    h('.card', {}, h('h2', {}, 'Look'), line('Theme', 'System follows your computer.', chips([['system', 'System'], ['light', 'Light'], ['dark', 'Dark']], theme(), 'Theme', t => { theme(t); drawTop(); })),
      line('Animations', 'Small movements on this page.', chips([['on', 'On'], ['off', 'Off']], motion(), 'Animations', motion))),
    h('.card', {}, h('h2', {}, 'Login'), line('This browser', 'You stay logged in for 30 days.', h('button', { onclick: () => app.querySelector('[data-key=n-out]').click() }, 'Log out')),
      line('Password', 'To change it, run "dumpsure reset-password" on the server.')),
    h('.card', {}, h('h2', {}, 'About'), line('Dumpsure', 'Backups of databases, Docker volumes and folders that are proven to restore.', h('span.soft', {}, s.version)),
      data.update && line(`Dumpsure ${data.update.version} is out`, 'Your backups and settings stay.', h('button', { onclick: () => { telling = true; drawNews(); scrollTo(0, 0); news.querySelector('[data-key=copy]')?.focus(); } }, 'Update now')),
      line('Look for new versions', 'Once a day, Dumpsure asks GitHub for the newest version number. Nothing about you or your data is sent.', updates),
      line('Free and open source', 'If it helps you, a star or a coffee helps it grow.', h('.chips', {}, link('star', 'Star on GitHub', 'https://github.com/saikatnjm/dumpsure'), link('cup', 'Buy me a coffee', 'https://buymeacoffee.com/njmsaikat'))),
      h('h3.under', {}, 'Under the hood'), h('dl.facts', {}, [['Program size', s.program], ['Memory now', s.memory], ['Started in', s.started_in]].filter(f => f[1]).map(f => h('div', {}, h('dt', {}, f[0]), h('dd', {}, f[1])))),
      line('One program', 'Written in Rust, with its own small web server. This page is plain JavaScript.'),
      line('History', 'Kept in one SQLite file, built in. There is no other database to run.'),
      line('Backups', "Made by your database's own tools, inside its own container, so you can always restore them without Dumpsure. Files become a normal .tar.gz, and a SQLite database is copied safely while it is in use."),
      line('Speed', 'Mostly up to your database and disk. On a 2019 laptop, 1 GB took between 20 seconds and just over a minute to back up.'))));
}

start();

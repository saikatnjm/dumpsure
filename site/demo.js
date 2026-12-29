// Stands in for the server, so the real Dumpsure page runs here on made-up data. Nothing is sent or saved.
(() => {
  const now = () => Math.floor(Date.now() / 1000), DAY = 86400;
  const at = (days, hour) => { const d = new Date(); d.setHours(hour, 0, 0, 0); d.setDate(d.getDate() - days); return Math.floor(d / 1000); };
  const no = (what, next) => { throw { what, next }; };
  const size = b => b < 1e6 ? `${Math.round(b / 1e3)} KB` : b < 1e9 ? `${(b / 1e6).toFixed(1)} MB` : `${(b / 1e9).toFixed(2)} GB`;
  const folder = '/var/backups/dumpsure', wait = ms => new Promise(r => setTimeout(r, ms));
  const dbs = [
    { id: 1, type: 'PostgreSQL', version: '17.2', container: 'shop-db', database: 'shop', tables: 24, rows: 1204331, bytes: 84.2e6 },
    { id: 2, type: 'MySQL', version: '8.4.7', container: 'website', database: 'blog', tables: 11, rows: 48210, bytes: 6.4e6 },
    { id: 3, type: 'MariaDB', version: '11.8.5', container: 'clients-db', database: 'crm', tables: 37, rows: 310577, bytes: 31.8e6 },
    { id: 5, type: 'MongoDB', version: '8.0.4', container: 'chat-db', database: 'chat', tables: 9, rows: 642118, bytes: 58.7e6 },
    { id: 6, type: 'Redis', version: '7.4.1', container: 'cache', database: 'all keys', tables: 1, rows: 18324, bytes: 2.1e6 },
    { id: 4, type: 'Files', container: 'a Docker volume', database: 'shop-uploads', tables: 2318, rows: 412.6e6, bytes: 396.1e6 },
  ].map(d => ({ user: null, folder, fresh: null, step: null, testing: false, ...d }));
  const spare = { 'forum-db': { type: 'MySQL', version: '8.4.7', database: 'forum', tables: 18, rows: 92418, bytes: 12.6e6 } };
  const plan = { on: true, backup_at: 120, test_day: 0, test_at: 180, daily: 7, weekly: 4, monthly: 6 };
  let channels = { email: 'you@example.com', from: '', host: 'smtp.example.com', port: 587, user: 'you@example.com', webhook: '', ping: '' }, bucket = null;
  let backups = [], tests = [], next = 1;

  const free = [{ name: 'blog-images', used_by: ['website'], database: null }, { name: 'shop-data', used_by: ['shop-db'], database: 'shop-db' }];
  const isFiles = d => d.type === 'Files', files = d => `${d.tables.toLocaleString('en-US')} files`;
  const many = (n, word) => `${n.toLocaleString('en-US')} ${word}${n === 1 ? '' : 's'}`, names = d => ({ MongoDB: ['collection', 'document'], Redis: ['database', 'key'] })[d.type] ?? ['table', 'row'];
  const words = d => isFiles(d) ? `${files(d)} match, ${size(d.rows)}.` : `${many(d.tables, names(d)[0])} and ${many(d.rows, names(d)[1])} match.`;
  function backup(d, when, error) {
    const back = Math.max(0, (now() - when) / DAY), stamp = new Date(when * 1000 - new Date().getTimezoneOffset() * 6e4).toISOString().slice(0, 16).replace('T', '_').replace(':', '');
    const b = { id: next++, db: d.id, type: d.type, container: d.container, database: d.database, at: when, status: error ? 'failed' : 'ok', bytes: d.bytes * (1 - back * 0.004), rows: isFiles(d) ? `${files(d)}, ${size(d.rows)}` : many(Math.round(d.rows * (1 - back * 0.004)), names(d)[1]),
      removed: false, there: !error, tested: null, name: `${d.database.replace(" ", "_")}_${stamp}.${isFiles(d) ? 'tar.gz' : ({ PostgreSQL: 'dump', MongoDB: 'archive.gz', Redis: 'rdb.gz' })[d.type] ?? 'sql.gz'}`, sha256: Array.from({ length: 64 }, (_, i) => ((next * 7 + i * i * 3 + d.id) % 16).toString(16)).join(''), what: error ?? null };
    backups.unshift(b);
    return b;
  }
  function test(d, b, when, took) {
    b.tested = !b.broken;
    const t = { db: d.id, backup: b.id, container: d.container, database: d.database, at: when, status: b.broken ? 'failed' : 'ok', backup_at: b.at, took: `${took} seconds`, note: b.broken ? null : words(d),
      what: b.broken ? 'The backup file was changed or damaged after it was saved: its checksum is wrong.' : null };
    tests.unshift(t);
  }
  // Two weeks of nights with one bad Tuesday, a test every Sunday, and only what the plan keeps.
  const tonight = at(0, 2) < now() ? 0 : 1;
  for (let n = 13 + tonight; n >= tonight; n--) for (const d of dbs) {
    const when = at(n, 2) + d.id * 20, week = new Date(when * 1000).getDay(), old = n >= 7 + tonight;
    const b = backup(d, when, d.id === 2 && week === 2 && !old ? 'The disk is almost full, so nothing was written.' : null);
    if (week === 0) test(d, b, at(n, 3) + d.id * 40, 8 + d.id * 3);
    if (old && week !== 0) { b.removed = true; b.there = false; }
  }

  const good = d => backups.find(b => b.db === d.id && b.status === 'ok'), last = d => tests.find(t => t.db === d.id);
  const slot = (minutes, weekday) => {
    const d = new Date(); d.setHours(Math.floor(minutes / 60), minutes % 60, 0, 0);
    while (d <= new Date() || (weekday != null && d.getDay() !== weekday)) d.setDate(d.getDate() + 1);
    return Math.floor(d / 1000);
  };
  function look(d) {
    const g = good(d), t = last(d), failed = t?.status === 'failed', newer = failed && g.id > t.backup;
    const safe = failed && tests.find(x => x.db === d.id && x.status === 'ok');
    return { id: d.id, type: d.type, container: d.container, database: d.database, user: d.user, folder: d.folder, fresh: d.fresh, step: d.step, testing: d.testing, warning: null,
      problem: failed ? { what: t.what, next: newer ? 'You have a newer backup since then. Press Test now to check it.' : 'Back up again, then test the new backup. Keep your older backups until one passes.', test: newer } : null,
      safe: safe ? { id: safe.backup, backup_at: safe.backup_at } : null,
      proven: t && !failed ? { at: t.at, took: t.took, note: t.note, backup_at: t.backup_at, latest: g.id === t.backup } : null,
      good: g ? { doubt: failed && t.backup === g.id, id: g.id, at: g.at, size: size(g.bytes), tables: isFiles(d) ? files(d) : many(d.tables, names(d)[0]), rows: isFiles(d) ? size(d.rows) : g.rows } : null };
  }

  async function work(d, testing) {
    if (d.step) return;
    d.testing = testing;
    const steps = isFiles(d) ? (testing ? ['Checking the file', 'Restoring into a temporary volume', 'Comparing every file', 'Cleaning up'] : ['Looking through the files', 'Copying the files', 'Saving the file']) : testing ? ['Checking the file', 'Starting a temporary database', 'Restoring the backup', `Comparing ${names(d).join('s and ')}s`, 'Cleaning up']
      : ['Connecting to the database', `Counting ${names(d)[1]}s`, 'Copying the database', 'Saving the file'];
    if (testing && good(d).broken) steps.length = 1;
    d.step = steps[0];
    for (const s of steps) { d.step = s; await wait(900); }
    if (testing) test(d, good(d), now(), 4); else backup(d, now());
    d.step = null;
  }
  const find = id => dbs.find(d => d.id === id) ?? no('That database is not here any more.', 'Reload the page.');
  const site = url => { try { return new URL(url).host; } catch { return no('That address is not right.', 'It should start with https://'); } };

  const answers = {
    me: () => ({ setup: false, in: true }),
    logout: () => ({}),
    status: () => ({ now: now(), databases: dbs.map(look), next_backup: plan.on ? slot(plan.backup_at) : null, next_test: plan.on ? slot(plan.test_at, plan.test_day) : null, alerts: !!(channels.email || channels.webhook), alert_problem: null }),
    activity: () => {
      const places = {};
      for (const b of backups) if (b.status === 'ok' && !b.removed) { const p = places[dbs.find(d => d.id === b.db)?.folder ?? folder] ??= [0, 0]; p[0]++; p[1] += b.bytes; }
      const all = Object.entries(places);
      return { backups: backups.map(b => ({ ...b, size: size(b.bytes) })), tests, places: all.map(([place, [count, n]]) => ({ place, count, size: size(n) })), used: size(all.reduce((n, p) => n + p[1][1], 0)), versions: Object.fromEntries(dbs.map(d => [d.id, d.version])) };
    },
    settings: () => ({ plan, alerts: channels, smtp: true, bucket, version: 'demo', updates: true, program: '2.6 MB', memory: '4.9 MB', started_in: '0.09 s' }),
    'settings/plan': b => Object.assign(plan, b) && {},
    'settings/alerts': b => {
      const { password, webhook_url: hook, ping_url: ping, ...rest } = b;
      channels = { ...channels, ...rest, webhook: hook == null ? channels.webhook : hook && site(hook), ping: ping == null ? channels.ping : ping && site(ping) };
      return {};
    },
    'settings/alerts/test': () => ({}),
    'settings/updates': () => ({}),
    'settings/bucket': b => {
      if (!b.bucket) no('The bucket name is not right.', 'Enter only its name, such as my-backups.');
      bucket = { ...b, secret: undefined };
      return { path: `s3://${b.bucket}/${b.prefix}`.replace(/\/$/, '') };
    },
    containers: () => ({ containers: [...dbs.filter(d => !isFiles(d)).map(d => ({ name: d.container, type: d.type })), ...Object.entries(spare).map(([name, d]) => ({ name, type: d.type }))].sort((a, b) => a.name.localeCompare(b.name)), volumes: [...free, ...dbs.filter(d => d.container === 'a Docker volume').map(d => ({ name: d.database, used_by: [], database: null }))], folder, bucket: bucket && `s3://${bucket.bucket}` }),
    find: b => ({ databases: [...dbs.filter(d => d.container === b.container).map(d => d.database), ...(spare[b.container] ? [spare[b.container].database] : [])] }),
    databases: b => {
      const old = dbs.find(d => d.container === b.container && d.database === b.database), place = b.folder === 'bucket' ? `s3://${bucket.bucket}` : b.folder;
      if (old) { old.folder = place; old.user = b.user; return { id: old.id }; }
      const d = { user: b.user, fresh: null, step: null, testing: false, id: Math.max(0, ...dbs.map(x => x.id)) + 1, container: b.container, ...(spare[b.container] ?? { type: 'Files', database: b.database, tables: 640, rows: 58.3e6, bytes: 55.9e6 }), folder: place };
      if (isFiles(d) && b.container === 'a folder' && !b.database.startsWith('/')) no('The folder must be a full path.', 'Start it with /, for example /srv/website.');
      dbs.push(d);
      return { id: d.id };
    },
    'databases/remove': b => { const d = find(b.id); dbs.splice(dbs.indexOf(d), 1); if (isFiles(d)) return {}; spare[d.container] = { type: d.type, version: d.version, database: d.database, tables: d.tables, rows: d.rows, bytes: d.bytes }; return {}; },
    backup: b => { work(find(b.id), false); return {}; },
    test: b => { work(find(b.id), true); return {}; },
    columns: () => ({ columns: [['public', 'orders', 'created_at'], ['public', 'customers', 'last_seen']] }),
    fresh: b => { find(b.id).fresh = b.fresh; return {}; },
  };
  window.fetch = async (path, options) => {
    await wait(60);
    let status = 200, body;
    try { body = answers[path.replace('/api/', '')](options?.body ? JSON.parse(options.body) : null); } catch (e) { if (!e.what) throw e; status = 400; body = e; }
    return new Response(JSON.stringify(body), { status });
  };

  // For the button beside the demo: damages the newest shop backup, then tests it.
  window.damage = () => {
    const d = dbs[0];
    if (!d || d.step) return;
    good(d).broken = true;
    work(d, true);
    if (location.hash.length > 2) location.hash = '#/'; else dispatchEvent(new Event('hashchange'));
  };
  document.addEventListener('click', e => {
    if (e.target.closest?.('a[download]')) { e.preventDefault(); alertBox('This is a demo, so there is no file to download.'); }
  });
  function alertBox(words) {
    document.querySelector('.toast')?.remove();
    const t = Object.assign(document.createElement('div'), { className: 'toast', textContent: words });
    t.setAttribute('role', 'status'); document.body.append(t); setTimeout(() => t.remove(), 4000);
  }
  // The landing page and the demo share one theme.
  addEventListener('storage', e => { if (e.key === 'theme') { window.useTheme(); } });
  window.useTheme = () => {
    const t = localStorage.getItem('theme') || 'system';
    document.documentElement.dataset.theme = t === 'system' ? (matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light') : t;
    dispatchEvent(new Event('hashchange'));
  };
  // Opening the landing page must not pull the keyboard into the demo.
  const focus = HTMLElement.prototype.focus;
  let used = parent === window;
  for (const e of ['pointerdown', 'keydown']) addEventListener(e, () => { used = true; }, { capture: true, once: true });
  HTMLElement.prototype.focus = function (o) { if (used) focus.call(this, o); };
})();

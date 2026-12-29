(function () {
  'use strict';
  const { h, bytes, signed, count, when, ago, api, setOffsets, offsetAt, matchTheme, oneAtATime, chart, legend } = window.UsageLens;
  const root = document.getElementById('usagelens');
  if (!root) return;
  matchTheme(root);
  const ADDED = 'var(--ul-a)', REMOVED = 'var(--ul-b)';
  const RANGES = [['24h', 'Last 24 hours'], ['today', 'Today'], ['week', 'This week'], ['month', 'This month'], ['year', 'This year'], ['custom', 'Custom']];
  const TABS = [['overview', 'Overview'], ['containers', 'Containers'], ['folders', 'Folders'], ['files', 'Find big files'], ['docker', 'Docker health']];
  const state = { tab: location.hash.slice(1) || 'overview', range: 'week', from: '', to: '', path: '', way: 'write', place: 'all', open: null, search: { min: '10', sort: 'largest' } };
  if (!TABS.some(t => t[0] === state.tab)) state.tab = 'overview';
  let status = null;

  const head = h('div'), body = h('div', { class: 'ul-stack' });
  root.replaceChildren(head, body);

  // ---------------------------------------------------------------- pieces
  const tile = (label, value, note) => h('div', { class: 'ul-tile' }, h('span', { class: 'ul-muted' }, label), h('b', {}, value), note && h('span', { class: 'ul-muted ul-small' }, note));
  const section = (title, note, ...content) => h('section', {}, h('div', { class: 'ul-row ul-spread', style: { marginBottom: '8px' } }, h('h2', {}, title), note), content);
  const note = (...text) => h('p', { class: 'ul-note' }, text);
  const bar = (value, max) => h('div', { class: 'ul-bar', style: { width: Math.max(0.5, value / (max || 1) * 100) + '%' } });
  function table(columns, rows) {
    return h('div', { class: 'ul-scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, columns.map(c => h('th', { class: c.right && 'ul-r', title: c.title, style: c.width && { width: c.width } }, c.name)))),
      h('tbody', {}, rows.map(r => h('tr', {}, r.map((cell, i) => h('td', { class: [columns[i].right && 'ul-r ul-num', columns[i].path && 'ul-path'].filter(Boolean).join(' ') }, cell)))))));
  }
  const largest = list => list.reduce((a, b) => Math.max(a, b), 1);
  const link = (text, action) => h('button', { class: 'ul-link', type: 'button', onclick: action }, text);
  function copyButton(text) {
    const button = h('button', { type: 'button' }, 'Copy');
    button.addEventListener('click', async () => {
      try { await navigator.clipboard.writeText(text); } catch (e) {
        // Clipboard access needs HTTPS; plain http:// servers use the old way.
        const area = h('textarea', { style: { position: 'fixed', opacity: 0 } }, text);
        document.body.append(area); area.select(); document.execCommand('copy'); area.remove();
      }
      button.textContent = 'Copied'; setTimeout(() => { button.textContent = 'Copy'; }, 1500);
    });
    return button;
  }

  // ---------------------------------------------------------------- header
  function rangeParams() {
    if (state.range !== 'custom') return { range: state.range };
    return { first: state.from, last: state.to };
  }
  function drawHead() {
    const scan = status.scan, disks = status.storage.disks;
    const asleep = disks.filter(d => d.asleep).length;
    const scanText = scan.disk
      ? (scan.waiting ? `Scan paused for ${scan.waiting} (${scan.disk})` : `Scanning ${scan.disk}: ${count(scan.progress.files)} files, ${bytes(scan.progress.bytes)}`)
      : `${Object.keys(status.scans).length} of ${disks.length} disks scanned` + (asleep ? `, ${asleep} asleep and left alone` : '');
    const scanNow = h('button', { type: 'button', disabled: !!scan.disk, title: 'Reads folder information from disks that are awake', onclick: () => act('/scan', {}) }, 'Scan now');
    head.replaceChildren(
      h('div', { class: 'ul-row ul-spread' },
        h('div', { class: 'ul-row' },
          h('span', { class: 'ul-tag ul-readonly', 'data-icon': '✓', title: 'The Linux kernel blocks this program from writing, renaming or deleting files. It checks this every time it starts.' }, 'Read-only, enforced by the kernel'),
          status.limited
            ? h('span', { class: 'ul-tag ul-readonly', 'data-icon': '✓', title: 'The Linux kernel does not let this program use more than this, whatever goes wrong inside it.' }, 'At most half a core and 512 MB')
            : h('span', { class: 'ul-tag ul-warning', 'data-icon': '!', title: 'Linux can limit how much this program uses, but only once Docker has started a container. If one is running now, press Apply in the settings of Usage Lens. Without that limit it still has low priority and at most 1 GB of address space per process.' }, 'Not limited by the kernel')),
        h('div', { class: 'ul-row' }, h('span', { class: 'ul-muted ul-small' }, scanText), scanNow)),
      status.storage_error ? note('Unraid state could not be read: ', status.storage_error) : '',
      h('div', { class: 'ul-row ul-tabs', role: 'tablist' }, TABS.map(([id, name]) =>
        h('button', { type: 'button', role: 'tab', 'aria-selected': String(state.tab === id), onclick: () => go(id) }, name))));
  }
  async function act(route, params) {
    try { await api(route, params, true); setTimeout(() => alone(poll), 6000); } catch (e) { alert(e.message); }
  }
  function rangeBar() {
    const row = h('div', { class: 'ul-row ul-end' }, RANGES.map(([id, name]) =>
      h('button', { type: 'button', 'aria-pressed': String(state.range === id), onclick: () => pick(id) }, name)));
    if (state.range === 'custom') {
      const field = key => h('input', { type: 'date', value: state[key], 'aria-label': key === 'from' ? 'First day' : 'Last day', onchange: e => { state[key] = e.target.value; if (state.from && state.to && state.from <= state.to) refresh(); } });
      row.append(field('from'), h('span', { class: 'ul-muted' }, 'to'), field('to'));
    }
    return row;
  }
  function pick(id) {
    state.range = id;
    if (id === 'custom' && !state.from) {
      const day = t => new Date((t + offsetAt(t)) * 1000).toISOString().slice(0, 10);
      state.from = day(status.now - 6 * 86400); state.to = day(status.now);
    }
    refresh();
  }
  const go = tab => { state.tab = tab; history.replaceState(null, '', '#' + tab); drawHead(); refresh(); };

  // ---------------------------------------------------------------- tabs
  function coverage(r) {
    if (!r.points.length) return note('Nothing recorded for this period yet. Recording started ', when(status.since || status.now), ' and adds a point every 5 minutes.');
    return r.data_from > r.range.from + 2 * r.step && note('Recording started ', when(r.data_from), ', so this period is only partly covered.');
  }

  async function overview() {
    const r = await api('/report', rangeParams());
    const disks = status.storage.disks, size = disks.reduce((n, d) => n + d.size, 0), used = size - disks.reduce((n, d) => n + d.free, 0);
    const net = r.total.added - r.total.removed;
    const change = [{ name: 'Added', color: ADDED, get: p => p.added }, { name: 'Removed', color: REMOVED, get: p => p.removed, down: true }];
    const traffic = [{ name: 'Written', color: ADDED, get: p => p.disk.write }, { name: 'Read', color: REMOVED, get: p => p.disk.read }];
    const base = { points: r.points, step: r.step, range: { from: Math.max(r.range.from, r.data_from - r.step), to: Math.min(r.range.to, status.now + r.step) } };
    const byDisk = Object.fromEntries(r.disks.map(d => [d.name, d])), io = Object.fromEntries(r.disk_io.map(d => [d.name, d]));
    return [rangeBar(), coverage(r),
      h('div', { class: 'ul-tiles' }, tile('Added', bytes(r.total.added)), tile('Removed', bytes(r.total.removed)), tile('Net change', signed(net)),
        h('div', { class: 'ul-tile' }, h('span', { class: 'ul-muted' }, 'Space used'), h('b', {}, bytes(used)), h('div', { class: 'ul-meter' }, h('i', { style: { width: (size ? used / size * 100 : 0) + '%' } })), h('span', { class: 'ul-muted ul-small' }, `${bytes(size - used)} free of ${bytes(size)}`))),
      r.points.length > 0 && h('div', { class: 'ul-two' },
        section('Space used', null, chart({ ...base, label: 'Space used over time', area: true, series: [{ name: 'used', color: ADDED, get: p => p.used }] })),
        section('Added and removed', legend(change), chart({ ...base, label: 'Data added and removed over time', series: change }))),
      r.points.length > 0 && section('Disk traffic', legend(traffic), chart({ ...base, height: 160, label: 'Bytes read from and written to disks', series: traffic })),
      section('Folders that changed most', r.folders && h('span', { class: 'ul-muted ul-small' }, `estimate: scan of ${when(r.folders.from, 'date')} compared with ${when(r.folders.to, 'date')}`),
        r.folders && r.folders.rows.length
          ? table([{ name: 'Folder', path: true }, { name: 'Change', right: true }, { name: 'Size now', right: true }], r.folders.rows.slice(0, 12).map(f => [link(f[0], () => { state.path = f[0]; go('folders'); }), (f[3] ? 'at least ' : '') + signed(f[2]), f[1] === null ? 'under ' + bytes(r.folders.floor) : bytes(f[1])]))
          : note(r.folders ? 'No folder changed noticeably between these scans.' : 'This needs complete scans of every disk, sleeping ones too, from two different days with the same disks and settings.'),
        r.folders && r.folders.smallest > 5e9 && h('p', { class: 'ul-muted ul-small' }, `Data was written between the scans of your disks, so changes under ${bytes(r.folders.smallest)} are uncertain and left out.`)),
      section('Disks', null, table([{ name: 'Disk' }, { name: 'State' }, { name: 'Used', width: '22%' }, { name: 'Free', right: true }, { name: 'Added', right: true }, { name: 'Removed', right: true }, { name: 'Read', right: true }, { name: 'Written', right: true }],
        disks.map(d => { const c = byDisk[d.name] || { added: 0, removed: 0 }, t = io[d.name] || { read: 0, write: 0 }; return [d.name, d.asleep ? 'asleep' : 'awake', h('div', { class: 'ul-meter', title: `${bytes(d.size - d.free)} of ${bytes(d.size)}` }, h('i', { style: { width: (d.size ? (d.size - d.free) / d.size * 100 : 0) + '%' } })), bytes(d.free), bytes(c.added), bytes(c.removed), bytes(t.read), bytes(t.write)]; }))),
      h('p', { class: 'ul-muted ul-small' }, 'Added and removed are measured by comparing free space every 5 minutes. Data added and deleted within the same 5 minutes cancels out. Moves between cache and array count for each disk but not for the total.')];
  }

  /* docker.img traffic also lands on the disk that holds the image, so it is listed but not summed. */
  const direct = (io, k) => io.pool[k] + io.array[k] + io.other[k];
  const measured = (io, k) => Math.max(direct(io, k), io.docker[k]);
  const PLACES = {
    all: ['Everything', (io, k) => measured(io, k) + io.shares_est[k], 'Measured traffic plus the estimate for user shares'],
    pool: ['Cache', (io, k) => io.pool[k], 'Measured directly on cache and other pools'],
    array: ['Array', (io, k) => io.array[k], 'Measured directly on array disks'],
    docker: ['docker.img', (io, k) => io.docker[k], 'Measured inside the Docker image'],
    shares: ['User shares', (io, k) => io.shares_est[k], 'Estimated traffic through /mnt/user'],
  };
  const WAYS = { write: 'Written', read: 'Read' };
  const amount = (io, place, way) => (['all', 'shares'].includes(place) && io.shares_est[way] ? '≈ ' : '') + bytes(PLACES[place][1](io, way));
  const choice = (key, options) => h('div', { class: 'ul-row', role: 'group' }, options.map(([id, name]) =>
    h('button', { type: 'button', 'aria-pressed': String(state[key] === id), onclick: () => { state[key] = id; refresh(); } }, name)));
  async function containers() {
    const r = await api('/report', rangeParams());
    const way = state.way, get = c => PLACES[state.place][1](c, way), list = r.containers.slice().sort((a, b) => get(b) - get(a)), max = largest(list.map(get));
    const parts = [rangeBar(), coverage(r)];
    if (!list.length) return parts.concat(note('No container traffic recorded for this period.'));
    parts.push(h('div', { class: 'ul-row ul-gap' }, choice('way', Object.entries(WAYS)), h('span', { class: 'ul-muted' }, 'ranked by'), choice('place', Object.entries(PLACES).map(([id, p]) => [id, p[0]]))));
    if (state.open && list.some(c => c.name === state.open)) {
      const detail = await api('/container', { name: state.open, ...rangeParams() });
      const points = detail.points.map(([t, io]) => ({ t, io }));
      const guess = points.some(p => p.io.shares_est.write || p.io.shares_est.read) ? '≈ ' : '';
      const series = [{ name: guess + 'Written', color: ADDED, get: p => PLACES.all[1](p.io, 'write') }, { name: guess + 'Read', color: REMOVED, get: p => PLACES.all[1](p.io, 'read') }];
      const step = points.length > 1 ? Math.min(...points.slice(1).map((p, i) => p.t - points[i].t)) : r.step;
      parts.push(section(state.open, legend(series), chart({ points, step, range: { from: points.length ? points[0].t : r.range.from, to: Math.min(r.range.to, status.now + step) }, label: `Traffic of ${state.open}`, series })));
    }
    parts.push(table([{ name: 'Container' }, { name: `${WAYS[way]}: ${PLACES[state.place][0]}`, width: '24%' }, ...Object.values(PLACES).map(p => ({ name: p[0], title: p[2], right: true }))],
      list.map(c => [link(c.name, () => { state.open = state.open === c.name ? null : c.name; refresh(); }), bar(get(c), max), ...Object.keys(PLACES).map(p => amount(c, p, way))])));
    parts.push(h('p', { class: 'ul-muted ul-small' }, '≈ marks an estimate. Unraid does the disk work for /mnt/user itself, so the kernel cannot say exactly which container caused it. Usage Lens shares out the real total among containers that had files open there. Cache, Array and docker.img are measured. docker.img traffic also reaches the disk holding the image, so the columns overlap.'));
    return parts;
  }

  async function folders() {
    const tree = await api('/tree', { path: state.path }), max = largest(tree.entries.map(e => e.bytes));
    const names = state.path.split('/').filter(Boolean);
    const open = path => { state.path = path; refresh(); };
    const crumbs = h('div', { class: 'ul-row' }, link('All shares', () => open('')), names.map((n, i) => [h('span', { class: 'ul-muted' }, '/'), link(n, () => open(names.slice(0, i + 1).join('/')))]));
    const scanned = Object.values(status.scans);
    if (!scanned.length) return [note('Folders have not been measured yet. The first scan starts by itself about 10 minutes after the array, or press Scan now.')];
    const oldest = Math.min(...scanned.map(x => x.finished)), missing = status.storage.disks.filter(d => !status.scans[d.name]).map(d => d.name);
    const unreadable = Object.keys(status.scans).filter(d => status.scans[d].unreadable > 0);
    const rows = tree.entries.map(e => [e.deeper ? link(e.name, () => open([...names, e.name].join('/'))) : e.name, bar(e.bytes, max), bytes(e.bytes), count(e.files), e.newest ? when(e.newest, 'date') : '', e.disks.map(d => d[0]).join(', ')]);
    if (tree.rest_bytes > 0) rows.push([h('span', { class: 'ul-muted' }, 'Files here and small folders'), bar(tree.rest_bytes, max), bytes(tree.rest_bytes), '', '', '']);
    return [crumbs,
      missing.length > 0 && note('Not included yet: ', missing.join(', '), '. Sleeping disks are not woken for a scan.', ' ', link('Scan all disks, including sleeping ones', () => confirm('This wakes every sleeping disk once. Continue?') && act('/scan', { wake: 1 }))),
      Object.values(status.scans).some(x => x.incomplete) && note('One of the disks holds so many files that a memory limit was reached. Some folders are not listed.'),
      unreadable.length > 0 && note('Some folders could not be read on ', unreadable.join(', '), '. Check that disk for file system errors. Folder changes over time are not recorded until this is solved.'),
      h('div', { class: 'ul-tiles' }, tile(names.length ? names[names.length - 1] : 'All shares', bytes(tree.bytes), `${count(tree.files)} files, measured ${ago(oldest, status.now)}`)),
      table([{ name: 'Folder', path: true }, { name: '', width: '28%' }, { name: 'Size', right: true }, { name: 'Files', right: true }, { name: 'Last change', right: true }, { name: 'On' }], rows)];
  }

  function files() {
    const q = state.search, out = h('div', { class: 'ul-stack' });
    const input = (key, props) => h('input', { value: q[key] || '', ...props, oninput: e => { q[key] = e.target.value; }, onkeydown: e => { if (e.key === 'Enter') run(); } });
    const select = (key, options) => { const el = h('select', { onchange: e => { q[key] = e.target.value; run(); } }, options.map(([v, n]) => h('option', { value: v }, n))); el.value = q[key] || options[0][0]; return el; };
    const field = (name, el) => h('label', {}, name, el), min = input('min', { type: 'number', min: 0, step: 'any', style: { width: '90px' } });
    const quick = h('div', { class: 'ul-row' }, h('span', { class: 'ul-muted' }, 'Larger than'), [1, 5, 10, 20, 50, 100].map(n => h('button', { type: 'button', onclick: () => { q.min = min.value = String(n); run(); } }, n + ' GB')));
    const form = h('div', { class: 'ul-row ul-end' }, field('At least (GB)', min), field('At most (GB)', input('max', { type: 'number', min: 0, step: 'any', style: { width: '90px' } })),
      field('Name contains', input('text', { type: 'text', placeholder: 'mkv, backup…' })), field('Inside folder', input('under', { type: 'text', placeholder: 'media/tv' })),
      field('Disk', select('disk', [['', 'Any'], ...status.storage.disks.map(d => [d.name, d.name])])),
      field('Not changed for', select('older_days', [['', 'Any time'], ['30', '30 days'], ['180', '6 months'], ['365', '1 year'], ['730', '2 years']])),
      field('Order', select('sort', [['largest', 'Largest first'], ['oldest', 'Oldest first'], ['newest', 'Newest first']])),
      h('button', { type: 'button', 'aria-pressed': 'true', onclick: () => run() }, 'Search'));
    const gb = v => v === undefined || v === '' ? undefined : Math.round(parseFloat(v) * 1e9);
    async function run() {
      out.classList.add('ul-loading');
      try {
        const r = await api('/files', { ...q, min: gb(q.min), max: gb(q.max), limit: 500 });
        const sparse = f => f.allocated < f.size * 0.9 ? ` (${bytes(f.allocated)} on disk)` : '';
        out.replaceChildren(
          h('div', { class: 'ul-row ul-spread' }, h('b', {}, `${count(r.count)} files, ${bytes(r.bytes)}`), r.files.length > 0 && h('button', { type: 'button', onclick: () => csv(r.files) }, 'Save list as CSV')),
          r.scanned < r.disks ? note(`${r.scanned} of ${r.disks} disks have been scanned so far; results cover only those.`) : '',
          (gb(q.min) || 0) < r.floor ? note(`Only files of ${bytes(r.floor)} and larger are indexed. You can lower this in Settings.`) : '',
          r.files.length ? table([{ name: 'File', path: true }, { name: 'Size', right: true }, { name: 'Last changed', right: true }, { name: 'Disk' }, { name: '' }], r.files.map(f => [f.path, bytes(f.size) + sparse(f), when(f.modified, 'date'), f.disk, copyButton('/mnt/user/' + f.path)])) : note('No files match.'),
          r.count > r.files.length ? h('p', { class: 'ul-muted' }, `Showing the first ${r.files.length}.`) : '');
      } catch (e) { out.replaceChildren(note(e.message)); }
      out.classList.remove('ul-loading');
    }
    run();
    return [quick, form, h('p', { class: 'ul-muted ul-small' }, 'Searches use the index from the last scan, so they are instant and do not touch your disks.'), out];
  }
  function csv(list) {
    // A leading = + - @ would be run as a formula by spreadsheet programs.
    const cell = v => '"' + String(v).replace(/^[=+\-@\t\r]/, "'$&").replace(/"/g, '""') + '"';
    const lines = [['path', 'disk', 'size_bytes', 'on_disk_bytes', 'modified']].concat(list.map(f => [f.path, f.disk, f.size, f.allocated, new Date(f.modified * 1000).toISOString()]));
    const url = URL.createObjectURL(new Blob([lines.map(l => l.map(cell).join(',')).join('\r\n')], { type: 'text/csv' }));
    h('a', { href: url, download: 'big-files.csv' }).click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  const SEVERITY = { critical: ['!', 'Critical'], warning: ['!', 'Warning'], info: ['i', 'Suggestion'] };
  const RISK = { readonly: ['✓', 'Only shows information'], changes: ['!', 'Changes a setting'], deletes: ['!', 'Deletes data'] };
  const tag = (kind, [icon, text]) => h('span', { class: 'ul-tag ul-' + kind, 'data-icon': icon }, text);
  function finding(f) {
    return h('article', { class: 'ul-find' },
      h('div', { class: 'ul-row' }, tag(f.severity, SEVERITY[f.severity]), h('h3', {}, f.container ? `${f.container}: ${f.title}` : f.title), h('span', { class: 'ul-muted ul-small' }, f.confidence === 'confirmed' ? 'Confirmed' : 'Likely, please check')),
      h('p', {}, f.detail),
      f.evidence.length > 0 && h('details', { open: f.severity !== 'info' }, h('summary', {}, 'What was seen'), h('ul', {}, f.evidence.map(e => h('li', {}, e)))),
      f.fix.length > 0 && h('div', {}, h('b', {}, 'How to fix it'), h('ol', {}, f.fix.map(e => h('li', {}, e)))),
      f.commands.map(c => h('div', {}, h('div', { class: 'ul-row ul-small', style: { marginBottom: '4px' } }, tag(c.risk, RISK[c.risk]), h('span', {}, c.what)), h('div', { class: 'ul-cmd' }, h('code', {}, c.text), copyButton(c.text)))));
  }
  const alone = oneAtATime();
  let dockerTimer = 0, lastDocker = null;
  async function askDocker(params) {
    try {
      await api('/docker', params, true);
      // Known now, even if the next answer gets lost.
      if (lastDocker) lastDocker.job = params.start ? 'asked' : 'stopping';
    } catch (e) { alert(e.message); }
    refresh();
  }
  const HEAVY = 'To measure a container, Docker looks through its files. If Docker keeps its data on btrfs or ZFS, it even compares all of them with the image. Usage Lens does one container at a time and rests in between, but Docker and the server can still be slow meanwhile. With many containers this can take an hour or more. You can stop at any time.\n\nMeasure now?';
  function waitForDocker(delay) {
    dockerTimer = setTimeout(async () => {
      if (state.tab !== 'docker') return;
      if (document.hidden || !status) waitForDocker(delay);
      else if (!await alone(refresh)) waitForDocker(500); // soon, or another request may be in the way every time
    }, delay);
  }
  async function docker() {
    const mine = turn;
    let d = null, silent;
    try { d = await api('/docker'); } catch (e) { silent = e.message; }
    if (mine !== turn) return []; // a newer request is on its way, and this answer may be old
    clearTimeout(dockerTimer);
    if (silent) waitForDocker(10000);
    // Keep what was there: a measurement may still run, and then its Stop button is needed.
    d = lastDocker = d || lastDocker;
    if (!d) throw new Error(silent);
    if (!d.job) return [note('Usage Lens is being updated. Please reload this page in a minute.')]; // still the old service
    if (!silent && d.job !== 'idle') waitForDocker(d.job === 'running' ? 10000 : 3000);
    const known = d.containers.filter(c => c.layer_bytes !== null), missing = d.containers.length - known.length;
    const u = d.usage || {}, sum = (list, f) => list.reduce((n, x) => n + (f(x) || 0), 0), logs = Object.values(d.logs).reduce((a, b) => a + b, 0);
    const parts = [['Images', u.layers_bytes], [known.length && missing ? `Container data (${known.length} of ${d.containers.length} measured)` : 'Container data', known.length ? sum(known, c => c.layer_bytes) : null], ['Volumes', u.volumes ? sum(u.volumes, v => v.bytes) : null], ['Logs', Object.keys(d.logs).length ? logs : null]].map(p => [p[0], p[1] ?? null]);
    const max = largest(parts.map(p => p[1]));
    return [
      h('div', { class: 'ul-row ul-spread' }, h('span', { class: 'ul-muted' }, d.job === 'stopping' ? 'Stopping after this container…' : d.waiting || d.measuring ? (d.waiting ? `Paused for ${d.waiting}` : 'Measuring containers') + (d.measuring ? `: ${d.measuring[0]} of ${d.measuring[1]} done` : '') : d.job !== 'idle' ? 'Measuring starts…' : d.measured ? `Containers measured ${ago(d.measured, status.now)}` : 'Containers not measured yet'),
        d.job !== 'idle' ? h('button', { type: 'button', disabled: d.job === 'stopping', onclick: () => askDocker({ stop: 1 }) }, 'Stop') : h('button', { type: 'button', disabled: !!d.offline, onclick: () => confirm(HEAVY) && askDocker({ start: 1 }) }, 'Measure containers')),
      silent && note('This may be out of date: Usage Lens did not answer just now. Trying again. ', silent),
      d.offline && note(d.offline),
      !known.length && d.job === 'idle' && !d.offline && note('Containers are measured only when you ask, because that is hard work for Docker. The Containers tab already shows which ones write the most to docker.img.'),
      d.measure_error && note('Not everything could be measured. ', d.measure_error),
      h('div', { class: 'ul-two' },
        d.fs && section(d.is_image ? 'docker.img' : 'Disk holding Docker', null, h('div', { class: 'ul-tile' }, h('b', {}, `${Math.round((d.fs[0] - d.fs[1]) / d.fs[0] * 100)}% full`), h('div', { class: 'ul-meter' }, h('i', { style: { width: (d.fs[0] - d.fs[1]) / d.fs[0] * 100 + '%' } })), h('span', { class: 'ul-muted ul-small' }, `${bytes(d.fs[0] - d.fs[1])} of ${bytes(d.fs[0])}`))),
        section('What is in it', null, table([{ name: 'Kind' }, { name: '', width: '45%' }, { name: 'Size', right: true }], parts.map(p => [p[0], p[1] === null ? '' : bar(p[1], max), p[1] === null ? 'not measured' : bytes(p[1])])))),
      section('Problems and suggestions', null, d.findings.length ? d.findings.map(finding) : note(d.measured ? 'No problems found.' : 'No problems found so far. Some checks need the containers to be measured.'),
        d.findings.length > 0 && h('p', { class: 'ul-muted ul-small' }, 'Usage Lens never runs these commands. Read them first, then run them yourself in the Unraid terminal if you agree.')),
      section('Containers', null, table([{ name: 'Container' }, { name: 'State' }, { name: 'Written inside the container', right: true, title: 'Lives in docker.img and is lost when the container is updated' }, { name: 'Logs', right: true }, { name: 'Folder mappings', path: true }],
        d.containers.slice().sort((a, b) => (b.layer_bytes || 0) - (a.layer_bytes || 0)).map(c => [c.name, c.running ? 'running' : 'stopped', c.layer_bytes === null ? '' : bytes(c.layer_bytes), c.id in d.logs ? bytes(d.logs[c.id]) : '',
          h('details', {}, h('summary', {}, `${c.mounts.length} ${c.mounts.length === 1 ? 'mapping' : 'mappings'}`), c.mounts.map(m => h('div', { class: 'ul-small' }, `${m.target} → ${m.source || m.kind}${m.writable ? '' : ' (read only)'}`)))])))];
  }

  // ---------------------------------------------------------------- loop
  const VIEWS = { overview, containers, folders, files, docker };
  let turn = 0;
  async function refresh() {
    const mine = ++turn;
    body.classList.add('ul-loading');
    let content;
    try { content = await VIEWS[state.tab](); } catch (e) { content = [note(e.message)]; }
    if (mine !== turn) return; // a newer request is on its way
    body.replaceChildren(...content.flat().filter(Boolean));
    body.classList.remove('ul-loading');
  }
  async function poll() {
    try {
      status = await api('/status'); setOffsets(status.offsets); drawHead(); return true;
    } catch (e) {
      head.replaceChildren(note(e.off ? e.message + ' To start it again, choose Yes in its settings. ' : `Usage Lens is not answering: ${e.message} It runs while the array is started. `, h('a', { href: '/Settings/UsageLensSettings' }, 'Open settings')));
      body.replaceChildren(); status = null; return false;
    }
  }
  const busy = () => document.hidden || root.contains(document.activeElement) && document.activeElement.matches('input, select, [tabindex]');
  function start() {
    alone(async () => { if (await poll()) await refresh(); });
    let ticks = 0, quiet = 0;
    setInterval(() => {
      if (document.hidden || quiet-- > 0) return;
      alone(async () => {
        const before = status, ok = await poll();
        quiet = ok ? 0 : 2; // ask less often while there is no answer: the server may be in trouble
        // Searching and reading are not interrupted by background updates.
        if (ok && (!before || (++ticks % 6 === 0 && !busy() && ['overview', 'containers'].includes(state.tab)))) await refresh();
      });
    }, 10000);
  }
  start();
})();

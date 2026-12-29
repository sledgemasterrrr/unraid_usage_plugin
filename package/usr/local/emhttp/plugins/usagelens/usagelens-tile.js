(function () {
  'use strict';
  const { h, bytes, signed, api, matchTheme } = window.UsageLens;
  const root = document.getElementById('usagelens-tile');
  if (!root) return;
  matchTheme(root);
  const PERIODS = [['today', 'Today'], ['week', 'This week'], ['month', 'This month'], ['year', 'This year']];
  const custom = h('div'), main = h('div');
  const from = h('input', { type: 'date', 'aria-label': 'First day' }), to = h('input', { type: 'date', 'aria-label': 'Last day' });
  let offset = 0;

  const cells = c => [c.added, c.removed].map(n => h('td', { class: 'ul-r ul-num' }, bytes(n))).concat(h('td', { class: 'ul-r ul-num' }, signed(c.added - c.removed)));
  async function showCustom() {
    if (!from.value || !to.value || from.value > to.value) return;
    const day = v => Date.parse(v + 'T00:00:00Z') / 1000 - offset;
    try {
      const r = await api('/report', { from: day(from.value), to: day(to.value) + 86400 });
      custom.replaceChildren(h('table', {}, h('tbody', {}, h('tr', {}, h('td', {}, 'Selected days'), cells(r.total)))));
    } catch (e) { custom.replaceChildren(h('p', { class: 'ul-muted' }, e.message)); }
  }
  from.addEventListener('change', showCustom);
  to.addEventListener('change', showCustom);

  async function refresh() {
    try {
      const d = await api('/summary');
      offset = d.offset;
      const top = d.top.map(c => c.name).join(', ');
      main.replaceChildren(
        h('table', {}, h('thead', {}, h('tr', {}, ['', 'Added', 'Removed', 'Net'].map((n, i) => h('th', { class: i && 'ul-r' }, n)))),
          h('tbody', {}, PERIODS.map(([key, name]) => h('tr', {}, h('td', {}, name), cells(d[key]))))),
        h('p', { class: 'ul-small', style: { padding: '6px 8px' } }, h('span', { class: 'ul-muted' }, 'Busiest containers today: '), top || 'none yet'),
        d.problems > 0 ? h('p', { class: 'ul-small', style: { padding: '0 8px 6px' } }, h('a', { href: '/UsageLens#docker' }, `${d.problems} Docker ${d.problems === 1 ? 'problem' : 'problems'} to look at`)) : '');
    } catch (e) { main.replaceChildren(h('p', { class: 'ul-muted', style: { padding: '6px 8px' } }, 'Not running. Usage Lens starts with the array.')); }
  }
  root.replaceChildren(main, h('div', { class: 'ul-row', style: { padding: '2px 8px' } }, h('span', { class: 'ul-muted ul-small' }, 'Other days'), from, to), custom);
  refresh();
  setInterval(() => { if (!document.hidden) refresh(); }, 60000);
})();

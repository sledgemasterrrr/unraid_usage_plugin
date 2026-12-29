/* Shared helpers. DOM is built with textContent only: file and container names are untrusted
   input, and script injection in the Unraid webGui would run as root. */
(function () {
  'use strict';
  const SVG = 'http://www.w3.org/2000/svg';

  function fill(el, props, children) {
    for (const [key, value] of Object.entries(props || {})) {
      if (value === undefined || value === null || value === false) continue;
      if (key.startsWith('on')) el.addEventListener(key.slice(2), value);
      else if (key === 'style') Object.assign(el.style, value);
      else el.setAttribute(key, value === true ? '' : value);
    }
    for (const child of children.flat(3)) {
      if (child === undefined || child === null || child === false) continue;
      el.append(child instanceof Node ? child : String(child));
    }
    return el;
  }
  const h = (tag, props, ...children) => fill(document.createElement(tag), props, children);
  const s = (tag, props, ...children) => fill(document.createElementNS(SVG, tag), props, children);

  /* Decimal units, like the rest of Unraid: 1 GB = 1,000,000,000 bytes. */
  function bytes(n) {
    const units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'];
    let v = Math.abs(n), i = 0;
    while (v >= 999.5 && i < units.length - 1) { v /= 1000; i++; }
    const digits = i === 0 || v >= 99.95 ? 0 : v >= 9.995 ? 1 : 2;
    return (n < 0 ? '−' : '') + v.toFixed(digits) + ' ' + units[i];
  }
  const signed = n => (n > 0 ? '+' : '') + bytes(n);
  const count = n => Number(n).toLocaleString('en-US');

  /* All times are shown on the server's clock. */
  let offsets = [[0, 0]];
  const setOffsets = list => { offsets = list; };
  /* The offset that was in force at `t`: summer dates keep summer time in winter. */
  const offsetAt = t => (offsets.findLast(o => o[0] <= t) || offsets[0])[1];
  const pad = n => String(n).padStart(2, '0');
  const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  function when(t, style) {
    const d = new Date((t + offsetAt(t)) * 1000);
    const day = d.getUTCDate() + ' ' + MONTHS[d.getUTCMonth()];
    const time = pad(d.getUTCHours()) + ':' + pad(d.getUTCMinutes());
    if (style === 'time') return time;
    if (style === 'day') return day;
    if (style === 'month') return MONTHS[d.getUTCMonth()] + ' ' + d.getUTCFullYear();
    if (style === 'date') return day + ' ' + d.getUTCFullYear();
    return day + ', ' + time;
  }
  function ago(t, now) {
    const sec = Math.max(0, now - t);
    if (sec < 90) return 'just now';
    if (sec < 5400) return Math.round(sec / 60) + ' min ago';
    if (sec < 129600) return Math.round(sec / 3600) + ' h ago';
    return Math.round(sec / 86400) + ' days ago';
  }

  async function api(route, params, post) {
    const query = new URLSearchParams({ r: route });
    for (const [k, v] of Object.entries(params || {})) if (v !== undefined && v !== '' && v !== null) query.set(k, v);
    // Sent as a form field, which every supported Unraid version accepts.
    const options = post ? { method: 'POST', body: new URLSearchParams({ csrf_token: window.csrf_token || '' }) } : {};
    // The answer comes within 5 seconds, or the server has other troubles.
    options.signal = AbortSignal.timeout(20000);
    const late = e => { if (e.name === 'TimeoutError') throw new Error('The server did not answer in time.'); throw e; };
    const reply = await fetch('/plugins/usagelens/include/api.php?' + query, options).catch(late);
    const data = await reply.json().catch(e => e.name === 'TimeoutError' ? late(e) : { error: 'The server sent an unreadable answer.' });
    if (data.error) throw Object.assign(new Error(data.error), { off: data.off === true });
    return data;
  }

  /* For what a page asks by itself: one thing at a time, whatever takes long or fails. */
  function oneAtATime() {
    let busy = false;
    return async work => {
      if (busy) return false;
      busy = true;
      try { await work(); } finally { busy = false; }
      return true;
    };
  }

  /* Light or dark is measured, not guessed from a theme name, so custom themes work too. The
     parent is asked, because our own style sheet already sets a color on `root`. */
  function matchTheme(root) {
    const probe = getComputedStyle(root.parentElement || root).color.match(/[\d.]+/g) || [0, 0, 0];
    const light = 0.299 * probe[0] + 0.587 * probe[1] + 0.114 * probe[2] > 128;
    root.classList.toggle('ul-dark', light);
  }

  window.UsageLens = { h, s, bytes, signed, count, when, ago, api, setOffsets, offsetAt, matchTheme, oneAtATime };
})();

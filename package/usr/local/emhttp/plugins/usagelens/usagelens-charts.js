/* Small SVG charts: one y axis, crosshair with tooltip, keyboard readable. */
(function () {
  'use strict';
  const { h, s, bytes, when } = window.UsageLens;
  const PAD = { top: 10, right: 8, bottom: 22, left: 62 };

  function niceStep(max, ticks) {
    const raw = max / ticks || 1;
    const unit = Math.pow(10, Math.floor(Math.log10(raw)));
    return [1, 2, 2.5, 5, 10].map(m => m * unit).find(v => v >= raw);
  }

  /* spec: { points, step, range, height, label, series: [{ key, name, color, down }], area, floor } */
  function chart(spec) {
    const box = h('div', { class: 'ul-chart' });
    const draw = () => render(box, spec);
    new ResizeObserver(entries => {
      const width = Math.round(entries[0].contentRect.width);
      if (width && width !== box.lastWidth) { box.lastWidth = width; draw(); }
    }).observe(box);
    return box;
  }

  function render(box, spec) {
    const { points, series, range, step } = spec;
    const width = box.lastWidth, height = spec.height || 180;
    const innerW = Math.max(10, width - PAD.left - PAD.right), innerH = height - PAD.top - PAD.bottom;
    const value = (p, sr) => sr.get(p);
    const ups = series.filter(x => !x.down), downs = series.filter(x => x.down);
    const max = Math.max(1, ...points.flatMap(p => ups.map(x => value(p, x))));
    const lowest = Math.max(0, ...points.flatMap(p => downs.map(x => value(p, x))));
    /* A usage line may start above zero, or small changes on a big array would be invisible. */
    let base = 0;
    if (spec.area && points.length) {
      const min = Math.min(...points.map(p => value(p, series[0])));
      if (max - min < max * 0.5) base = Math.max(0, min - (max - min) * 0.5 - max * 0.001);
    }
    const tick = niceStep(max - base + lowest, 4);
    const top = Math.ceil(max / tick) * tick, bottom = base ? Math.floor(base / tick) * tick : -Math.ceil(lowest / tick) * tick;
    const from = range.from, to = Math.max(range.to, from + step);
    const x = t => PAD.left + (t - from) / (to - from) * innerW;
    const y = v => PAD.top + (top - v) / (top - bottom || 1) * innerH;

    const svg = s('svg', { viewBox: `0 0 ${width} ${height}`, height, role: 'img', 'aria-label': spec.label });
    for (let v = bottom; v <= top + tick / 2; v += tick) {
      svg.append(s('line', { class: 'ul-grid', x1: PAD.left, x2: width - PAD.right, y1: y(v), y2: y(v) }),
        s('text', { x: PAD.left - 8, y: y(v) + 4, 'text-anchor': 'end' }, bytes(Math.abs(Math.round(v)))));
    }
    const span = to - from, style = span <= 2 * 86400 ? 'time' : span <= 100 * 86400 ? 'day' : 'month';
    const labels = Math.max(2, Math.min(7, Math.floor(innerW / 90)));
    let last = '';
    for (let i = 0; i < labels; i++) {
      const t = from + span * i / labels, text = when(t, style);
      if (text !== last) svg.append(s('text', { x: x(t), y: height - 6 }, text));
      last = text;
    }

    const mid = p => p.t + step / 2;
    if (spec.area) {
      const sr = series[0], runs = [];
      points.forEach((p, i) => {
        if (!i || p.t - points[i - 1].t > step * 1.5) runs.push([]);
        runs[runs.length - 1].push(p);
      });
      for (const run of runs) {
        const line = run.map((p, i) => (i ? 'L' : 'M') + x(mid(p)).toFixed(1) + ' ' + y(value(p, sr)).toFixed(1)).join('');
        const end = `L${x(mid(run[run.length - 1]))} ${y(bottom)}L${x(mid(run[0]))} ${y(bottom)}Z`;
        svg.append(s('path', { d: line + end, fill: sr.color, opacity: .1 }),
          s('path', { d: line, fill: 'none', stroke: sr.color, 'stroke-width': 2, 'stroke-linejoin': 'round', 'stroke-linecap': 'round' }));
        if (run.length === 1) svg.append(s('circle', { cx: x(mid(run[0])), cy: y(value(run[0], sr)), r: 4, fill: sr.color }));
      }
    } else {
      const slot = step / span * innerW, side = ups.length;
      const w = Math.max(1, Math.min(24, (slot - 2) / side - (side > 1 ? 1 : 0)));
      for (const p of points) {
        const draw = (sr, i, dir, n) => {
          const v = value(p, sr);
          if (!v) return;
          const len = Math.max(1, Math.abs(y(0) - y(v * dir))), r = Math.min(4, w / 2, len);
          const left = x(mid(p)) - (n * (w + 1) - 1) / 2 + i * (w + 1), tip = y(0) - dir * len;
          svg.append(s('path', { fill: sr.color, d: `M${left} ${y(0)}V${tip + dir * r}Q${left} ${tip} ${left + r} ${tip}H${left + w - r}Q${left + w} ${tip} ${left + w} ${tip + dir * r}V${y(0)}Z` }));
        };
        ups.forEach((sr, i) => draw(sr, i, 1, ups.length));
        downs.forEach((sr, i) => draw(sr, i, -1, downs.length));
      }
    }

    const cross = s('line', { class: 'ul-grid', y1: PAD.top, y2: height - PAD.bottom, visibility: 'hidden' });
    const hit = s('rect', { x: PAD.left, y: 0, width: innerW, height, fill: 'transparent', tabindex: 0, 'aria-label': spec.label + '. Use the arrow keys to read values.' });
    svg.append(cross, hit);
    const tip = h('div', { class: 'ul-tip', hidden: true, role: 'status' });
    let index = points.length - 1;
    const hide = () => { tip.hidden = true; cross.setAttribute('visibility', 'hidden'); };
    const show = i => {
      if (!points[i]) return;
      index = i;
      const p = points[i], px = x(mid(p));
      cross.setAttribute('x1', px); cross.setAttribute('x2', px); cross.setAttribute('visibility', 'visible');
      tip.replaceChildren(h('div', { class: 'ul-muted' }, when(p.t, step >= 86400 ? 'date' : undefined)),
        ...series.map(sr => h('div', {}, h('i', { class: 'ul-key', style: { background: sr.color, height: '3px', verticalAlign: '3px' } }),
          h('b', {}, bytes(value(p, sr))), ' ' + sr.name)));
      tip.hidden = false;
      const half = tip.offsetWidth + 14;
      tip.style.left = (px + half > width ? px - half : px + 14) + 'px';
    };
    hit.addEventListener('pointermove', e => {
      if (!points.length) return;
      const t = from + (e.clientX - svg.getBoundingClientRect().left - PAD.left) / innerW * span;
      show(points.reduce((best, p, i) => Math.abs(mid(p) - t) < Math.abs(mid(points[best]) - t) ? i : best, 0));
    });
    hit.addEventListener('pointerleave', hide);
    hit.addEventListener('focus', () => show(index));
    hit.addEventListener('blur', hide);
    hit.addEventListener('keydown', e => {
      const move = { ArrowLeft: -1, ArrowRight: 1 }[e.key];
      if (move) { e.preventDefault(); show(Math.max(0, Math.min(points.length - 1, index + move))); }
    });
    box.replaceChildren(svg, tip);
  }

  const legend = series => h('div', { class: 'ul-row ul-small ul-muted' },
    series.map(x => h('span', {}, h('i', { class: 'ul-key', style: { background: x.color } }), x.name)));

  Object.assign(window.UsageLens, { chart, legend });
})();

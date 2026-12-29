/* Tests for the web helpers, run by ./check.sh with plain Node: no packages needed. */
'use strict';
const test = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../package/usr/local/emhttp/plugins/usagelens/usagelens-lib.js'), 'utf8');

/* Just enough of a page to load the script. Text and elements stay apart, as in a browser. */
class Node {
  constructor(tag) { this.tag = tag; this.children = []; this.attributes = {}; this.style = {}; this.events = {}; }
  append(child) { this.children.push(child); }
  setAttribute(k, v) { this.attributes[k] = v; }
  addEventListener(k, f) { this.events[k] = f; }
}
function load(fetch) {
  const window = { csrf_token: 'secret' };
  const document = { createElement: t => new Node(t), createElementNS: (_, t) => new Node(t) };
  vm.runInNewContext(source, { window, document, Node, URLSearchParams, fetch, AbortSignal });
  return window.UsageLens;
}
const answers = body => async () => ({ json: async () => body });

test('sizes use decimal units and never show 1000 of a unit', () => {
  const { bytes, signed } = load();
  assert.equal(bytes(0), '0 B');
  assert.equal(bytes(999), '999 B');
  assert.equal(bytes(1000), '1.00 KB');
  assert.equal(bytes(999_999), '1.00 MB');
  assert.equal(bytes(10e9), '10.0 GB');
  assert.equal(bytes(20.5e9), '20.5 GB');
  assert.equal(bytes(4e12), '4.00 TB');
  assert.equal(bytes(5e18), '5000 PB');
  assert.equal(signed(2e9), '+2.00 GB');
  assert.equal(signed(-2e9), '−2.00 GB');
  assert.equal(signed(0), '0 B');
});

test('dates use the offset that was in force on that date', () => {
  const { setOffsets, offsetAt, when } = load();
  // Summer time from 1000000 on, winter time again from 9000000 on.
  setOffsets([[0, 3600], [1_000_000, 7200], [9_000_000, 3600]]);
  assert.equal(offsetAt(999_999), 3600);
  assert.equal(offsetAt(1_000_000), 7200);
  assert.equal(offsetAt(9_000_000), 3600);
  assert.equal(offsetAt(-5), 3600);
  assert.equal(when(0, 'time'), '01:00');
  assert.equal(when(86_400 * 30, 'time'), '02:00');
  assert.equal(when(0, 'date'), '1 Jan 1970');
});

test('ages read naturally, also when the clock is behind', () => {
  const { ago } = load();
  assert.equal(ago(100, 100), 'just now');
  assert.equal(ago(200, 100), 'just now');
  assert.equal(ago(0, 600), '10 min ago');
  assert.equal(ago(0, 7200), '2 h ago');
  assert.equal(ago(0, 86_400 * 3), '3 days ago');
});

test('names are added as text and empty parts are left out', () => {
  const { h } = load();
  const nasty = '<img src=x onerror=alert(1)>';
  const el = h('td', { title: nasty, hidden: false, open: true }, nasty, null, false, 0, [h('b')]);
  assert.deepEqual(el.children.slice(0, 2), [nasty, '0']);
  assert.equal(el.children[2].tag, 'b');
  assert.deepEqual(el.attributes, { title: nasty, open: '' });
});

test('only a POST carries the token, and it is not in the address', async () => {
  const calls = [];
  const { api } = load(async (url, options) => { calls.push([url, options]); return { json: async () => ({}) }; });
  await api('/files', { min: '10', name: '', folder: null, sort: 'a&b=c' });
  await api('/scan', {}, true);
  const [[get, getOptions], [post, postOptions]] = calls;
  assert.equal(get, '/plugins/usagelens/include/api.php?r=%2Ffiles&min=10&sort=a%26b%3Dc');
  assert.deepEqual(Object.keys(getOptions), ['signal'], 'a GET sends nothing besides the address');
  assert.ok(!post.includes('secret'));
  assert.equal(postOptions.method, 'POST');
  assert.equal(postOptions.body.get('csrf_token'), 'secret');
});

test('errors from the server and unreadable answers are reported', async () => {
  await assert.rejects(load(answers({ error: 'Not running.' })).api('/status'), /Not running/);
  await assert.rejects(load(answers({ error: 'Switched off.', off: true })).api('/status'), e => e.off === true);
  await assert.rejects(load(async () => ({ json: async () => { throw new Error('x'); } })).api('/status'), /unreadable/);
});

test('what a page asks by itself never overlaps, and a failure does not end it', async () => {
  const alone = load().oneAtATime();
  let finish, runs = 0;
  const first = alone(() => new Promise(done => { runs++; finish = done; }));
  assert.equal(await alone(() => { runs++; }), false);
  finish();
  assert.equal(await first, true);
  await assert.rejects(alone(async () => { throw new Error('x'); }));
  assert.equal(await alone(() => { runs++; }), true);
  assert.equal(runs, 2);
});

test('an answer that never comes is given up', async () => {
  const late = Object.assign(new Error('x'), { name: 'TimeoutError' });
  await assert.rejects(load(async () => { throw late; }).api('/status'), /in time/);
  await assert.rejects(load(async () => ({ json: async () => { throw late; } })).api('/status'), /in time/);
});

/* Runs the page itself, far enough to notice a name that does not exist. */
for (const file of ['usagelens.js', 'usagelens-tile.js']) {
  test(`${file} starts, asks once at a time and shows why there is no answer`, async () => {
    const read = name => fs.readFileSync(path.join(__dirname, '../package/usr/local/emhttp/plugins/usagelens', name), 'utf8');
    class El extends Node {
      constructor(tag) { super(tag); this.classList = { add() {}, remove() {}, toggle() {} }; }
      replaceChildren(...children) { this.children = children; }
      contains() { return false; }
    }
    const root = new El('div'), timers = [], later = [];
    let asked = 0;
    const window = { csrf_token: 'x', addEventListener() {} };
    const document = { hidden: false, createElement: t => new El(t), createElementNS: (_, t) => new El(t), getElementById: () => root, addEventListener() {} };
    const location = { hash: '' }, history = { replaceState() {} };
    const world = {
      window, document, location, history, Node, URLSearchParams, AbortSignal, setTimeout: f => later.push(f), clearTimeout() {},
      getComputedStyle: () => ({ color: 'rgb(0, 0, 0)' }), setInterval: f => timers.push(f),
      fetch: async () => { asked++; return { json: async () => ({ error: 'Switched off.', off: true }) }; },
    };
    for (const name of ['usagelens-lib.js', 'usagelens-charts.js', file]) vm.runInNewContext(read(name), world);
    const settle = () => new Promise(done => setImmediate(done));
    await settle();
    assert.equal(asked, 1);
    const text = node => typeof node === 'string' ? node : node.children.map(text).join('');
    assert.match(text(root), /Switched off\./);
    assert.equal(timers.length, 1);
    world.fetch = () => { asked++; return new Promise(() => {}); }; // no answer ever
    timers[0](); timers[0](); await settle(); timers[0](); await settle();
    assert.equal(asked, 2, 'asked again while a question was open');
  });
}

test('the Docker page says what a measurement waits for, also before it has begun', async () => {
  const read = name => fs.readFileSync(path.join(__dirname, '../package/usr/local/emhttp/plugins/usagelens', name), 'utf8');
  const source = read('usagelens.js');
  const line = source.split('\n').find(l => l.includes("d.job === 'stopping' ? 'Stopping"));
  const expression = line.slice(line.indexOf("d.job === 'stopping'"), line.indexOf("),", line.indexOf('not measured yet')));
  const say = d => vm.runInNewContext(expression, { d, ago: () => 'just now', status: {} });
  assert.equal(say({ job: 'running', waiting: 'x', measuring: null }), 'Paused for x');
  assert.equal(say({ job: 'running', waiting: 'x', measuring: [1, 7] }), 'Paused for x: 1 of 7 done');
  assert.equal(say({ job: 'running', waiting: null, measuring: [1, 7] }), 'Measuring containers: 1 of 7 done');
  assert.equal(say({ job: 'asked', waiting: null, measuring: null }), 'Measuring starts…');
});

test('the Docker page tries again soon if another request is in the way', async () => {
  const read = name => fs.readFileSync(path.join(__dirname, '../package/usr/local/emhttp/plugins/usagelens', name), 'utf8');
  const source = read('usagelens.js');
  const wait = source.slice(source.indexOf('  function waitForDocker'), source.indexOf('  async function docker()'));
  const timers = [];
  const world = { state: { tab: 'docker' }, status: {}, document: { hidden: false }, refresh() {}, dockerTimer: 0,
    setTimeout: (f, delay) => timers.push([f, delay]), alone: async () => world.free };
  vm.runInNewContext(wait + '\nwaitForDocker(10000);', world);
  world.free = false;
  await timers[0][0]();
  assert.equal(timers[1][1], 500);
  world.free = true;
  await timers[1][0]();
  assert.equal(timers.length, 2, 'the page sets the next one itself after an answer');
});

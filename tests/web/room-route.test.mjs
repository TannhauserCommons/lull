// A hub's Tor route for a room (web/room.js, docs/context/listen-along.md "Hiding a hub's address"): a room that began on
// the proxy says so on every call, and one whose hub lost the proxy stops on this device instead of going out directly.
// Run: node --test tests/web
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const rules = { exports: {} };
runInNewContext(readFileSync(new URL('../../web/room-rules.js', import.meta.url), 'utf8'), { module: rules, URL, TextEncoder, TextDecoder, btoa, atob });

/* timers that never keep the test process alive: room.js runs a clock for as long as its page lives */
const unref = (timer) => (fn, ms) => timer(fn, ms).unref();

/* room.js in a page of stubs: `hub` is what the hub answers (its endpoint, and a status for every relay call) */
function page(hub) {
  const calls = [], store = {};
  const fetch = (url, init = {}) => {
    const path = String(url).replace(/^.*api\/room\/relay\//, '');
    calls.push({ method: init.method, path, route: (init.headers || {})['x-room-route'] || null });
    return new Promise((ok) => setTimeout(() => ok(hub.relay(init.method, path)), 5));
  };
  const App = {
    data: { api: () => Promise.resolve({ relay: 'https://rooms.example.org', proxy: hub.proxy }), url: (p) => p, track: () => null },
    player: { state: { queue: [], index: 0 }, roomEnter() {}, roomLeave() {}, roomHold() {}, addToQueue() {} },
    store: { get: (k) => store[k], set: (k, v) => { store[k] = v; } },
    flag: () => true, on() {}, emit() {}, toast() {},
  };
  const win = { App, LullRoomRules: rules.exports, crypto, addEventListener() {} };
  runInNewContext(readFileSync(new URL('../../web/room.js', import.meta.url), 'utf8'), {
    window: win, location: { hash: '#/listen' }, fetch, crypto, TextEncoder, TextDecoder, btoa, atob, AbortController, console, setTimeout: unref(setTimeout), clearTimeout, setInterval: unref(setInterval), clearInterval, Date, Promise,
  });
  return { room: App.room, calls, view: () => store.room };
}
const settle = () => new Promise((ok) => setTimeout(ok, 60));
const invitation = { secret: 'AAAAAAAAAAAAAAAAAAAAAA', room: 'room1', relay: 'https://rooms.example.org', hostKey: 'AAAA' };

test('a guest on a Tor hub sends the route on its first call, and a later direct guest does not inherit it', async () => {
  const hub = { proxy: { address: '127.0.0.1:9050', reachable: true, link: 'unknown' }, relay: () => ({ status: 404, headers: { get: () => null }, json: () => Promise.resolve({}) }) };
  const p = page(hub);
  await assert.rejects(p.room.claim(invitation));
  assert.equal(p.calls[0].route, 'tor');
  hub.proxy = null;
  await assert.rejects(p.room.claim(invitation));
  assert.equal(p.calls.at(-1).route, null);
});

test('a host whose hub lost the proxy mid-room stops locally, says so and sends no DELETE', async () => {
  const hub = { proxy: { address: '127.0.0.1:9050', reachable: true, link: 'ok' }, lost: false };
  hub.relay = () => ({ status: hub.lost ? 409 : 200, headers: { get: () => null }, json: () => Promise.resolve(hub.lost ? { error: 'route_changed' } : { t: Date.now() }) });
  const p = page(hub);
  await p.room.start().catch((e) => { throw new Error("start: " + e.message + JSON.stringify(p.calls)); });
  assert.equal(p.view().phase, 'live');
  hub.proxy = null;
  hub.lost = true;
  const refused = await p.room.invite().then(() => null, (e) => e.message);
  assert.match(refused, /Tor proxy setting is gone/);
  await settle();
  assert.equal(p.view().phase, 'idle');
  assert.match(p.view().error, /Tor proxy setting is gone/);
  assert.deepEqual(p.calls.filter((c) => c.method === 'DELETE'), []);
  assert.ok(p.calls.every((c) => c.route === 'tor'), 'a call left without the route');
});

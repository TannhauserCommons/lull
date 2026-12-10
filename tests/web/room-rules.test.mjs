// Listen along's rules (web/room-rules.js, docs/context/listen-along.md, ADR-0106): what a room may share of a song, how a
// guest reads a snapshot, where its player should be, and the invitation and phrase two friends compare.
// Run: node --test tests/web
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const loaded = { exports: {} };
runInNewContext(readFileSync(new URL('../../web/room-rules.js', import.meta.url), 'utf8'), { module: loaded, URL, TextEncoder, TextDecoder, btoa, atob });
const R = loaded.exports;
// values built inside the script's own context compare as plain data
const plain = (x) => JSON.parse(JSON.stringify(x));

const SHARE = { source: 'songlink', link: 'https://listen.lullfm.workers.dev/1/song/Boards%20of%20Canada/Roygbiv?al=Music+Has+the+Right&len=151&mb=abc' };
const REF = '/1/song/Boards%20of%20Canada/Roygbiv?al=Music+Has+the+Right&len=151&mb=abc';

test('a song is shared as its public share path, and only when a public catalogue lists it', () => {
  assert.equal(R.refOf(SHARE), REF);
  assert.equal(R.refOf({ ...SHARE, source: 'lull' }), null, 'a song only lull knows is a place in the queue, not a name');
  assert.equal(R.refOf({ ...SHARE, link: 'http://listen.example/1/song/a/b' }), null, 'plain http is never shared');
  assert.equal(R.refOf(null), null);
});

test('a reference never carries an address, a file or anything but the share path', () => {
  assert.ok(R.refOk(REF));
  for (const bad of ['https://hub.example/1/song/a/b', '/1/song/a/b#frag', '/api/stream/abc', '/1/song/a/b?x=<script>', '/1/song/a', '../1/song/a/b', '/1/song/a/b/c']) {
    assert.equal(R.refOk(bad), false, bad);
  }
  assert.equal(R.refOk('/1/song/a/' + 'b'.repeat(800)), false, 'too long');
});

test('another edit of a song is no copy: its length must be within three seconds of the shared one', () => {
  assert.equal(R.refLength(REF), 151);
  assert.equal(R.compatible(REF, 153), true);
  assert.equal(R.compatible(REF, 155), false, 'a four-second difference is another edit');
  assert.equal(R.compatible('/1/song/a/b', 400), true, 'no length shared: nothing to compare');
});

test('a queue longer than 300 shares 300 songs around the playing one', () => {
  assert.deepEqual(plain(R.windowOf(120, 5)), [0, 120]);
  assert.deepEqual(plain(R.windowOf(1000, 0)), [0, 300]);
  assert.deepEqual(plain(R.windowOf(1000, 500)), [400, 700]);
  assert.deepEqual(plain(R.windowOf(1000, 990)), [700, 1000]);
});

const SNAP = { rev: 7, entries: [{ id: 'a1', ref: REF }, { id: 'b2', ref: null }], active: 'a1', state: 'playing', pos: 12.3456, clock: 1_700_000_000_000.4, listeners: 3, adds: true };

test('a snapshot round-trips whole, and a guest rebuilds only the fields it knows', () => {
  const sent = R.snapshot(SNAP);
  assert.deepEqual(plain(sent), { v: 1, rev: 7, entries: [{ id: 'a1', ref: REF }, { id: 'b2', ref: null }], active: 'a1', state: 'playing', pos: 12.346, clock: 1_700_000_000_000, listeners: 3, adds: true });
  const spy = { ...sent, hub: 'https://home.example', peer: 'someone', entries: sent.entries.map((e) => ({ ...e, path: 'C:/music/x.flac' })) };
  assert.deepEqual(plain(R.read(spy)), plain(sent), 'an extra field a sender added is dropped, not kept');
});

test('a guest refuses a snapshot that is not one', () => {
  const ok = R.snapshot(SNAP);
  const cases = {
    version: { ...ok, v: 2 }, rev: { ...ok, rev: 0 }, state: { ...ok, state: 'dancing' }, position: { ...ok, pos: -1 },
    'entry id': { ...ok, entries: [{ id: 'bad id!', ref: null }] }, 'repeated id': { ...ok, entries: [ok.entries[0], ok.entries[0]] },
    reference: { ...ok, entries: [{ id: 'a1', ref: 'https://hub.example/x' }] }, 'unknown active': { ...ok, active: 'zz' },
    'too many': { ...ok, entries: Array.from({ length: 301 }, (_, i) => ({ id: 'e' + i, ref: null })), active: null },
  };
  for (const [name, bad] of Object.entries(cases)) assert.equal(R.read(bad), null, name);
  assert.equal(R.read(null), null);
  assert.equal(R.read('x'), null);
});

test('only a newer revision is news', () => {
  assert.equal(R.newer(7, 8), true);
  assert.equal(R.newer(7, 7), false);
  assert.equal(R.newer(7, 6), false);
  assert.equal(R.newer(7, '9'), false);
});

test('a playing host moves on from its anchor; a paused or buffering one holds it', () => {
  const at = (state) => ({ pos: 10, clock: 1000, state });
  assert.equal(R.positionAt(at('playing'), 3500), 12.5);
  assert.equal(R.positionAt(at('paused'), 3500), 10);
  assert.equal(R.positionAt(at('buffering'), 3500), 10);
});

test('a guest loads the active song, follows play and pause, and seeks only past 0.5 s and not twice in 3 s', () => {
  const snap = { active: 'a1', state: 'playing', pos: 10, clock: 0 };
  const here = { active: 'a1', pos: 10.2, ready: true, lastCorrection: 0, now: 5000 };
  assert.deepEqual(plain(R.plan(snap, { ...here, active: 'zz' })), { load: true, playing: true, at: 15, correct: false });
  assert.deepEqual(plain(R.plan(snap, { ...here, pos: 14.9 })), { load: false, playing: true, at: 15, correct: false }, '0.1 s off: left alone');
  assert.equal(R.plan(snap, { ...here, pos: 14 }).correct, true, '1 s off: seek');
  assert.equal(R.plan(snap, { ...here, pos: 14, lastCorrection: 3000 }).correct, false, 'sought 2 s ago: not chased');
  assert.equal(R.plan(snap, { ...here, pos: 14, ready: false }).correct, false, 'nothing loaded to seek');
  assert.deepEqual(plain(R.plan({ ...snap, state: 'paused' }, { ...here, pos: 14 })), { load: false, playing: false, at: 10, correct: true });
});

const KEY = 'BDE7hHnP7mC1rYxwQmYVNIB5yXQ2kqyH8wVJw0CEyFeVuL3bhmpLCqS6qQdcc1uN0a1hqKjXkM5fnWdyKZsLRaw';
const ROOM = 'qJ3x9Zk2mT7vB1nW', SECRET = 'Zk2mT7vB1nWqJ3x9';

test('an invitation is a landing-page link whose # carries the room, its secret, the host key and the endpoint', () => {
  const link = R.inviteLink({ room: ROOM, secret: SECRET, hostKey: KEY, relay: 'https://rooms.example.org' });
  assert.ok(link.startsWith('https://tannhausercommons.github.io/lull/listen#'));
  assert.deepEqual(plain(R.readInvite(link)), { room: ROOM, secret: SECRET, hostKey: KEY, relay: 'https://rooms.example.org' });
  assert.deepEqual(plain(R.readInvite(link.split('#')[1])), plain(R.readInvite(link)), 'what follows the # alone reads too');
});

test('an invitation that is cut short, from a newer lull, or names no usable endpoint is refused with a sentence', () => {
  const link = R.inviteLink({ room: ROOM, secret: SECRET, hostKey: KEY, relay: 'https://rooms.example.org' });
  for (const bad of ['', 'nonsense', link.slice(0, -9), R.inviteLink({ room: ROOM, secret: SECRET, hostKey: KEY, relay: 'http://rooms.example.org' }),
    R.inviteLink({ room: ROOM, secret: SECRET, hostKey: KEY, relay: 'https://u:p@rooms.example.org' }),
    R.inviteLink({ room: ROOM, secret: 'short', hostKey: KEY, relay: 'https://rooms.example.org' })]) {
    assert.equal(typeof R.readInvite(bad).error, 'string', bad);
  }
});

test('an endpoint is an https origin, or a loopback http one, and nothing more', () => {
  assert.equal(R.origin('https://rooms.example.org/'), 'https://rooms.example.org');
  assert.equal(R.origin('http://127.0.0.1:8099'), 'http://127.0.0.1:8099');
  for (const bad of ['http://rooms.example.org', 'https://rooms.example.org/path', 'https://rooms.example.org/?q=1', 'ftp://x', 'nope']) assert.equal(R.origin(bad), null, bad);
});

test('the phrase is four words from three bytes, and the same bytes always give the same words', () => {
  assert.equal(R.WORD_COUNT, 64);
  assert.equal(new Set(R.phrase([0, 0, 0]).split(' ')).size, 1);
  assert.equal(R.phrase([0, 0, 0]), 'amber amber amber amber');
  assert.equal(R.phrase([255, 255, 255]), 'zephyr zephyr zephyr zephyr');
  assert.equal(R.phrase([0x00, 0x10, 0xc2]), 'amber anchor aspen april');
  assert.notEqual(R.phrase([1, 2, 3]), R.phrase([1, 2, 4]));
});

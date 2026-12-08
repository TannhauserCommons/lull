// Search's song groups (web/screens/song-groups.js, switch song-groups, ADR-0096): the rows a list shows, the copies a
// playing song looks up, and the files its source list merges. The group is the hub's answer for the Hall & Oates song
// (docs/context/discovery.md); a search lists the best match first, which the group's shown track is.
// Run: node --test tests/web
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';

const source = fs.readFileSync(new URL('../../web/screens/song-groups.js', import.meta.url), 'utf8');
const group = {
  id: 'sg-1',
  track: 't-song',
  versions: [
    { track: 't-song', releases: ['t-song-2'], tags: [], live: false, duration: 307 },
    { track: 't-edit', releases: [], tags: ['edit'], live: false, duration: 226 }
  ]
};
const solo = { id: 'sg-2', track: 't-solo', versions: [{ track: 't-solo', releases: [], tags: [], live: false, duration: 100 }] };

function load(answer) {
  const handlers = {};
  const looked = [];
  const albums = { 't-song-2': 'Greatest Hits' };
  const App = {
    data: { api: async () => answer, track: (id) => ({ album: albums[id] || '' }) },
    on: (name, fn) => { handlers[name] = fn; },
    player: { currentId: () => App.playing, playingFrom: () => App.from },
    from: { kind: 'search' },
    current: { path: '/search' }
  };
  vm.runInNewContext(source, { App, console });
  App.songGroups.attach({ watchSources: (id, on) => { looked.push(id); on({ done: true, sources: [], youtube: null }); return () => {}; } });
  return { App, G: App.songGroups, looked, play: (id) => { App.playing = id; handlers.player(); } };
}
const ids = (rows) => Array.from(rows, (r) => r.id);
const file = (peer, path) => ({ peer, path });

test('a group stands once at its first row, which is its shown track, and ids no group holds stand as they are', async () => {
  const { G } = load({ groups: [group] });
  await G.sync(['t-song-2', 't-other', 't-edit', 't-song']);
  assert.deepEqual(ids(G.collapse(['t-song-2', 't-other', 't-edit', 't-song'])), ['t-song-2', 't-other']);
  assert.deepEqual(ids(G.collapse(['t-edit', 't-song'])), ['t-edit']);
});

test('a new search starts without the last one\'s groups', async () => {
  const t = load({ groups: [group] });
  await t.G.sync(['t-song']);
  t.G.reset();
  assert.equal(t.G.group('t-song'), null);
});

test('the other copies of a row are its other versions and releases, named by what tells them apart', async () => {
  const { G } = load({ groups: [group, solo] });
  await G.sync(['t-song', 't-solo']);
  assert.deepEqual(Array.from(G.others('t-song'), (c) => [c.id, c.label, c.version]), [['t-song-2', 'Greatest Hits', false], ['t-edit', 'edit', true]]);
  assert.deepEqual(Array.from(G.others('t-solo')), []);
  assert.deepEqual(Array.from(G.others('t-edit')), [], 'only the shown track has copies to look up');
});

test('a playing song looks up each other copy once, and a song with no other copy looks up nothing', async () => {
  const t = load({ groups: [group, solo] });
  await t.G.sync(['t-song', 't-solo']);
  t.play('t-solo');
  assert.deepEqual(t.looked, []);
  t.play('t-song');
  t.play('t-song');
  assert.deepEqual(t.looked, ['t-song-2', 't-edit']);
});

test('a song played from an album, a playlist or the queue looks up and lists no other copy, even from the search page', async () => {
  const t = load({ groups: [group] });
  await t.G.sync(['t-song']);
  t.App.from = { kind: 'album' };
  t.play('t-song');
  assert.deepEqual(t.looked, []);
  t.App.current.path = '/album/al-1';
  assert.deepEqual(Array.from(t.G.others('t-song')), []);
  t.play('t-song');
  assert.deepEqual(t.looked, []);
  assert.deepEqual(Array.from(t.G.others('t-song')), []);
});

test('a song played from search and later from its album lists only its own files the second time', async () => {
  const t = load({ groups: [group] });
  await t.G.sync(['t-song']);
  t.play('t-song');
  t.App.current.path = '/album/al-1';
  t.App.from = { kind: 'album' };
  assert.deepEqual(Array.from(t.G.others('t-song')), []);
});

test('a song that started from search keeps its other copies when its sources are opened from the player elsewhere', async () => {
  const t = load({ groups: [group] });
  await t.G.sync(['t-song']);
  t.play('t-song');
  t.App.current.path = '/now';
  assert.equal(t.G.others('t-song').length, 2);
});

test('the source list holds every copy\'s files once, the other copies\' marked with where they came from', () => {
  const { G } = load({ groups: [] });
  const youtube = { id: 'yt' };
  const m = G.merge([file('a', 'x.flac')], null, [
    { copy: 'edit', track: 't-edit', sources: [file('a', 'x.flac'), file('b', 'y.mp3')], youtube },
    { copy: 'Greatest Hits', sources: [file('b', 'y.mp3'), file('c', 'z.mp3')], youtube: { id: 'yt2' } }
  ]);
  assert.deepEqual(Array.from(m.sources, (s) => [s.peer, s.copy || null]), [['a', null], ['b', 'edit'], ['c', 'Greatest Hits']]);
  assert.equal(m.youtube.id, 'yt', 'the first YouTube copy found');
  assert.equal(m.youtube.copy, 'edit');
  assert.equal(m.youtube.track, 't-edit', 'another version\'s files are played by that version\'s track');
  assert.equal(m.sources[1].track, 't-edit');
  assert.equal(Object.hasOwn(m.sources[2], 'track'), false, 'the same recording on another release stays under the song shown');
});

test('another copy\'s YouTube match is offered only when the song has none', () => {
  const { G } = load({ groups: [] });
  const own = { id: 'own' };
  const m = G.merge([], own, [{ copy: 'edit', sources: [], youtube: { id: 'other' } }]);
  assert.equal(m.youtube, own);
  assert.equal(Object.hasOwn(m.youtube, 'copy'), false);
});

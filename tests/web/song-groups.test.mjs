// Search's song groups (web/screens/song-groups.js, switch song-groups, ADR-0096): the rows a list shows, what
// "Play best copy" may pick, and where the controls appear. The group is the hub's answer for the Hall & Oates song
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
    { track: 't-edit', releases: [], tags: ['edit'], live: false, duration: 226 },
    { track: 't-live', releases: [], tags: ['live'], live: true, duration: 871 }
  ]
};
const solo = { id: 'sg-2', track: 't-solo', versions: [{ track: 't-solo', releases: [], tags: [], live: false, duration: 100 }] };

const RANK = { 'FLAC 16/44.1': 1e4, 'MP3 320': 320, 'MP3 128': 128 };
let capped = false;

function load(answer, cap = false) {
  capped = cap;
  const actions = {};
  const played = [];
  const html = (parts, ...values) => parts.reduce((out, p, i) => out + p + (i < values.length ? [].concat(values[i]).join('') : ''), '');
  const App = {
    html, ui: {}, hooks: {}, icon: () => '', data: { api: async () => answer, track: () => null }, fmt: { time: String },
    action: (name, fn) => { actions[name] = fn; }, openSheet: () => ({ el: {} }), closeTop() {}
  };
  const sandbox = { App, document: { createElement: () => ({}), head: { appendChild() {} } }, console };
  vm.runInNewContext(source, sandbox);
  const copies = {};
  App.songGroups.attach({
    copyOf: (id) => copies[id] || null, quality: (f) => RANK[f] || 0, streamable: (c) => !capped || c.format !== 'FLAC 16/44.1', playFound: (id, c) => played.push([id, c && c.peer]), pick() {}, paint() {}
  });
  return { App, G: App.songGroups, actions, played, copies };
}
const click = (id) => ({ getAttribute: () => id });
// A search row's copy as the hub sends it: ranked with no device rules, so meets is true and the other flags are false.
const copy = (peer, score, format) => ({ peer, path: peer + '.bin', format, score, meets: true, aboveMax: false, queueTooLong: false, leftOut: false });
const inResults = { closest: (sel) => (sel === '[data-region="results"]' ? {} : null) };
const elsewhere = { closest: () => null };
const plays = (t) => Array.from(t.played, (p) => Array.from(p));

test('a group stands once at its first row, which is its shown track, and ids no group holds stand as they are', async () => {
  const { G } = load({ groups: [group] });
  await G.sync(['t-song-2', 't-other', 't-edit', 't-song']);
  assert.deepEqual(Array.from(G.collapse(['t-song-2', 't-other', 't-edit', 't-song']), (r) => r.id), ['t-song-2', 't-other']);
  assert.deepEqual(Array.from(G.collapse(['t-edit', 't-song']), (r) => r.id), ['t-edit']);
});

test('a song with one version has no control, one with several has "N versions"', async () => {
  const { G } = load({ groups: [group, solo] });
  await G.sync(['t-song', 't-solo']);
  assert.equal(G.opener(G.group('t-solo')), '');
  const control = G.opener(G.group('t-song'));
  assert.ok(control.includes('data-act="sg-open"') && control.includes('3 versions'));
});

test('Play best copy takes the best quality among the studio versions, not the fastest peer, and never a live take or an edit', async () => {
  const t = load({ groups: [group] });
  await t.G.sync(['t-song']);
  t.copies['t-song'] = copy('fast-peer', 95, 'MP3 128');
  t.copies['t-song-2'] = copy('slow-peer', 20, 'MP3 320');
  t.copies['t-edit'] = copy('edit', 99, 'FLAC 16/44.1');
  t.copies['t-live'] = copy('live', 99, 'FLAC 16/44.1');
  t.actions['sg-play'](click('sg-1'));
  assert.deepEqual(plays(t), [['t-song-2', 'slow-peer']]);
});

test('Play best copy leaves out a copy the device profile does not allow, though it is the best quality', async () => {
  const t = load({ groups: [group] }, true);
  await t.G.sync(['t-song']);
  t.copies['t-song'] = copy('lossless', 60, 'FLAC 16/44.1');
  t.copies['t-song-2'] = copy('mp3', 40, 'MP3 320');
  t.actions['sg-play'](click('sg-1'));
  assert.deepEqual(plays(t), [['t-song-2', 'mp3']]);
});

test('Play best copy stays on the version a search named', async () => {
  const t = load({ groups: [{ ...group, track: 't-edit' }] });
  await t.G.sync(['t-edit']);
  t.copies['t-edit'] = copy('edit', 10, 'MP3 128');
  t.copies['t-song'] = copy('plain', 99, 'FLAC 16/44.1');
  t.actions['sg-play'](click('sg-1'));
  assert.deepEqual(plays(t), [['t-edit', 'edit']]);
});

test('Play best copy with no copy the profile allows plays the shown track as its own Play does', async () => {
  const t = load({ groups: [group] }, true);
  await t.G.sync(['t-song']);
  t.copies['t-song'] = copy('shown', 50, 'FLAC 16/44.1');
  t.copies['t-song-2'] = copy('other', 90, 'FLAC 16/44.1');
  t.copies['t-live'] = copy('live', 99, 'MP3 320');
  t.actions['sg-play'](click('sg-1'));
  assert.deepEqual(plays(t), [['t-song', 'shown']]);
});

test('versions and pooled sources are offered on search rows only', async () => {
  const t = load({ groups: [group] });
  await t.G.sync(['t-song']);
  assert.equal(t.App.hooks.trackVersions('t-song', elsewhere).length, 0);
  assert.equal(t.App.hooks.trackVersions('t-song', inResults).length, 1);
  assert.equal(t.G.sources('t-song', elsewhere), false);
});

test('a new search starts without the last one\'s groups', async () => {
  const t = load({ groups: [group] });
  await t.G.sync(['t-song']);
  t.G.reset();
  assert.equal(t.G.group('t-song'), null);
});

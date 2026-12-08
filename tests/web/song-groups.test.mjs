// Search's song groups (web/screens/song-groups.js, switch song-groups, ADR-0096): the rows a list shows, and what
// "Play best copy" may pick. The group is the hub's answer for the Hall & Oates song (docs/context/discovery.md).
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

function load(answer) {
  const actions = {};
  const played = [];
  const html = (parts, ...values) => parts.reduce((out, p, i) => out + p + (i < values.length ? [].concat(values[i]).join('') : ''), '');
  const App = {
    html, ui: {}, hooks: {}, icon: () => '', data: { api: async () => answer, track: () => null }, fmt: { time: String },
    action: (name, fn) => { actions[name] = fn; }, openSheet: () => ({ el: {} }), closeTop() {}
  };
  const sandbox = { App, document: { createElement: () => ({}), head: { appendChild() {} } }, console };
  vm.runInNewContext(source, sandbox);
  const rank = { 'FLAC 16/44.1': 1e4, 'MP3 320': 320 };
  const copies = {};
  App.songGroups.attach({
    quality: (f) => rank[f] || 0, fmt: (l) => ({ label: l }), copyOf: (id) => copies[id] || null,
    playCopy: (id, s) => played.push(['copy', id, s.format]), play: (id) => played.push(['play', id]), paint() {}, repaint() {}
  });
  return { G: App.songGroups, actions, played, copies };
}
const click = (id) => ({ getAttribute: () => id });

test('a group stands once at its first row, and ids no group holds stand as they are', async () => {
  const { G } = load({ groups: [group] });
  await G.sync(['t-song-2', 't-other', 't-edit', 't-song']);
  assert.deepEqual(Array.from(G.collapse(['t-song-2', 't-other', 't-edit', 't-song']), (r) => r.id), ['t-song', 't-other']);
  assert.deepEqual(Array.from(G.collapse(['t-song-2', 't-edit']), (r) => r.id), ['t-song-2']);
  assert.deepEqual(Array.from(G.collapse(['t-song', 't-edit']), (r) => r.id), ['t-song']);
});

test('a song with one version has no control, one with several has "N versions"', async () => {
  const { G } = load({ groups: [group, solo] });
  await G.sync(['t-song', 't-solo']);
  assert.equal(G.opener(G.group('t-solo')), '');
  const control = G.opener(G.group('t-song'));
  assert.ok(control.includes('data-act="sg-open"') && control.includes('3 versions'));
});

test('Play best copy takes the best studio copy found and never a live take', async () => {
  const t = load({ groups: [group] });
  await t.G.sync(['t-song']);
  t.copies['t-song-2'] = { format: 'MP3 320' };
  t.copies['t-edit'] = { format: 'FLAC 16/44.1' };
  t.copies['t-live'] = { format: 'FLAC 16/44.1' };
  t.actions['sg-play'](click('sg-1'));
  assert.deepEqual(Array.from(t.played, (p) => Array.from(p)), [['copy', 't-edit', 'FLAC 16/44.1']]);
});

test('Play best copy with only a live copy found plays the shown track', async () => {
  const t = load({ groups: [group] });
  await t.G.sync(['t-song']);
  t.copies['t-live'] = { format: 'FLAC 16/44.1' };
  t.actions['sg-play'](click('sg-1'));
  assert.deepEqual(Array.from(t.played, (p) => Array.from(p)), [['play', 't-song']]);
});

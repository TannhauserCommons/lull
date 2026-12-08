// themes:check's "the song never played on <route>" wait: the router keeps a route's path and query apart, so the
// route /search?q=velvet is on screen when App.current is { path: '/search', query: { q: 'velvet' } }. A full-route
// comparison against App.current.path alone was never true, so every themed search picture reported the song unplayed.
// Run: node --test tests/web
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { onRoute, splitRoute } from '../ui/route-match.mjs';

test('the route asked for is split the way the router splits a hash', () => {
  assert.deepEqual(splitRoute('/search?q=velvet'), { path: '/search', query: { q: 'velvet' } });
  assert.deepEqual(splitRoute('/search?q=velvet+underground%20live'), { path: '/search', query: { q: 'velvet underground live' } });
  assert.deepEqual(splitRoute('/settings/appearance'), { path: '/settings/appearance', query: {} });
});

test('the fixture search is on screen when the router has its path and its query apart', () => {
  assert.equal(onRoute({ path: '/search', query: { q: 'velvet' } }, splitRoute('/search?q=velvet')), true);
});

test('another search, the bare search page, or another page is not the route asked for', () => {
  const want = splitRoute('/search?q=velvet');
  assert.equal(onRoute({ path: '/search', query: { q: 'other' } }, want), false);
  assert.equal(onRoute({ path: '/search', query: {} }, want), false);
  assert.equal(onRoute({ path: '/home', query: { q: 'velvet' } }, want), false);
  assert.equal(onRoute(null, want), false);
});

test('a route with no query is on screen by its path', () => {
  assert.equal(onRoute({ path: '/home', query: {} }, splitRoute('/home')), true);
  assert.equal(onRoute({ path: '/album/x', query: {} }, splitRoute('/home')), false);
});

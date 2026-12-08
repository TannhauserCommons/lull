// The approved metadata navigation plan keeps names and destinations current when a catalog correction changes a song.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { artists, artistIds, tracks, trackIds } from '../ui/fixture-hub/library.mjs';

test('catalog identity corrections notify consumers after the merged song is available', () => {
  const window = {};
  runInNewContext(readFileSync(new URL('../../web/data.js', import.meta.url), 'utf8'), { window, console });
  const data = window.LullData, original = structuredClone(tracks[trackIds[0]]);
  const artist = artists[artistIds.find((id) => id !== original.artistId)];
  data.absorb({ tracks: { [original.id]: original } });
  const notices = [];
  data.onMoved = (ids) => notices.push({ ids: Object.keys(ids), artistId: data.track(original.id).artistId, artist: data.track(original.id).artist });
  data.absorb({ tracks: { [original.id]: { id: original.id, artistId: artist.id, artist: artist.name } } });
  assert.deepEqual(notices, [{ ids: [original.id], artistId: artist.id, artist: artist.name }]);
});

/* screens/song-groups.js: one search row per song (the `song-groups` switch, ADR-0096), loaded on first use so no other
   screen pays for it (discover.js asks for it, and only with the switch on).
   - The hub groups the recordings a page shows (POST /api/search/groups). A group is search-only: every action on a row
     still names a concrete track (the one shown), never the group, and the row is the ordinary song row: no new element,
     class or screen, so every design and theme dresses it as it dresses any song.
   - When a song plays from the search page, lull looks up the sources of every other copy folded into the row (the existing
     per-track lookup, a few at a time). The hub pools the files of the same recording on other releases into the song's own
     list; another version's files are only found for the listener to choose.
   - The player's source list for that song (discover.js's picker) lists those copies' files too, marked with the copy they
     came from. A file of another release of the same recording plays under the song shown; a file (or YouTube match) of
     another version plays that version's own track, because the hub only accepts a file for the recording it belongs to.
     Either way only the listener's pick moves the song; nothing switches by itself.
   - Only the search page does this: the same song played from an album, playlist or queue keeps its own sources. */
(function () {
  'use strict';
  var M = App.data;

  /* Lookups at once: each is the hub's own search for a copy, bounded and coalesced there. */
  var LOOKUPS_AT_ONCE = 3, MAX_COPIES = 8;
  var D = null;                                   // discover.js's helpers (attach)
  var G = { byTrack: {}, groups: {}, key: '', asking: null, warmed: {} };

  /* the groups of these track ids: one request at a time, and none for the ids already answered */
  function sync(ids) {
    var key = ids.join(',');
    if (!ids.length || key === G.key) return Promise.resolve(false);
    if (G.asking === key) return Promise.resolve(false);
    G.asking = key;
    return M.api('/api/search/groups', { method: 'POST', body: { trackIds: ids } }).then(function (res) {
      if (G.asking !== key) return false;
      G.asking = null; G.key = key; G.byTrack = {}; G.groups = {};
      (res.groups || []).forEach(function (g) {
        G.groups[g.id] = g;
        g.versions.forEach(function (v) { [v.track].concat(v.releases).forEach(function (id) { G.byTrack[id] = g; }); });
      });
      return true;
    }, function (err) { if (G.asking === key) G.asking = null; console.warn('Song groups failed:', err.message); return false; });
  }
  function reset() { G.byTrack = {}; G.groups = {}; G.key = ''; G.asking = null; G.warmed = {}; }

  /* the rows to draw for these ids: a group stands at its first row, which is its shown track (the best match search listed first,
     an edit when the query named it); an id the hub didn't group stands as it is */
  function collapse(ids) {
    var seen = {};
    return ids.reduce(function (rows, id) {
      var g = G.byTrack[id];
      if (!g) { rows.push({ id: id, group: null }); return rows; }
      if (seen[g.id]) return rows;
      seen[g.id] = true;
      rows.push({ id: id, group: g });
      return rows;
    }, []);
  }

  /* groups act where the listener chooses from search: the search page, and the song now playing from a search (its source
     list opened from the player bar elsewhere). A song played from an album, playlist or queue keeps its own sources. */
  function fromSearch() { var from = App.player && App.player.playingFrom(); return !!from && from.kind === 'search'; }
  function active(id) {
    return (App.current && App.current.path === '/search') || (fromSearch() && App.player.currentId() === id);
  }

  /* where a copy's files are said to come from: the other version it is, or the other release it is on */
  function label(v, id) {
    var t = M.track(id);
    return v.live ? 'live' : v.tags.length ? v.tags.join(' ') : (t && t.album) || '';
  }
  /* the other copies folded into the row of `id`, when it is a group's shown track and the search page is in play: [{ id,
     label, version }], `version` true for another recording's own track, false for the same recording on another release */
  function others(id) {
    if (!active(id)) return [];
    var g = G.groups[Object.keys(G.groups).filter(function (k) { return G.groups[k].track === id; })[0]];
    var out = [];
    if (!g) return out;
    g.versions.forEach(function (v) {
      [v.track].concat(v.releases).forEach(function (c) {
        if (c !== id && out.length < MAX_COPIES) out.push({ id: c, label: label(v, c), version: c === v.track });
      });
    });
    return out;
  }

  /* every file of `own` and of the other copies, once (a peer's file once; a YouTube copy only when the song has none), each
     other copy's marked with where it came from, and, for another version, with its own `track` (the one that plays it).
     `answers` is [{ copy, track?, sources, youtube }], one per other copy, in order. */
  function merge(own, ownYoutube, answers) {
    var seen = {}, mark = function (a) { return a.track ? { copy: a.copy, track: a.track } : { copy: a.copy }; }, sources = own.slice(), youtube = ownYoutube;
    own.forEach(function (s) { seen[s.peer + '|' + s.path] = 1; });
    answers.forEach(function (a) {
      (a.sources || []).forEach(function (s) {
        var k = s.peer + '|' + s.path;
        if (!seen[k]) { seen[k] = 1; sources.push(Object.assign({}, s, mark(a))); }
      });
      if (!youtube && a.youtube) youtube = Object.assign({}, a.youtube, mark(a));
    });
    return { sources: sources, youtube: youtube };
  }

  /* the lookups for a song that has just started: its other copies' sources, a few at a time, each song once per search */
  function warm(id) {
    var waiting = fromSearch() ? others(id) : [], running = 0;
    if (!waiting.length || G.warmed[id]) return;
    G.warmed[id] = true;
    (function next() {
      while (running < LOOKUPS_AT_ONCE && waiting.length) {
        running += 1;
        D.watchSources(waiting.shift().id, function (res) {
          if (res.error || res.done) { running -= 1; next(); }
        });
      }
    })();
  }
  App.on('player', function () {
    var id = App.player && App.player.currentId();
    if (id && D) warm(id);
  });

  App.songGroups = { attach: function (deps) { D = deps; }, sync: sync, reset: reset, collapse: collapse, others: others, merge: merge,
    group: function (id) { return G.byTrack[id] || null; } };
})();

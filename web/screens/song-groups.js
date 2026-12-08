/* screens/song-groups.js: one search row per song (the `song-groups` switch, ADR-0096), loaded on first use so no other
   screen pays for it (discover.js asks for it, and only with the switch on).
   - The hub groups the recordings a page shows (POST /api/search/groups). A group is search-only: every action on a row
     still names a concrete track (the one shown, or the version picked), never the group.
   - A row with more than one version gets one quiet control, "N versions", which opens a sheet: Play best copy, Sources
     (the copies of every version, pooled) and each version with its own Play and Sources.
   - Plain "Play best copy" picks among the copies search already holds (no lookups): the best format of the studio
     versions. A version's own Play and Sources stay on that recording.
   Built from lull's row, sheet, chip and pill components, so every design and theme dresses it as it dresses those. */
(function () {
  'use strict';
  var html = App.html, ui = App.ui, M = App.data, icon = App.icon;
  var style = document.createElement('style');
  style.textContent = '@layer screens {' + [
    '.sg-versions { list-style: none; margin: 0; padding: 0; display: grid; gap: var(--sp-2); }',
    '.sg-version { display: flex; align-items: center; gap: var(--sp-2); min-width: 0; }',
    '.sg-version__what { flex: 1 1 auto; min-width: 0; }',
    '.sg-status { margin: 0; }'
  ].join('\n') + '}';
  document.head.appendChild(style);

  /* Lookups per pooled list at once: each version's list is the hub's own search, so a long group is asked in turns. */
  var LOOKUPS_AT_ONCE = 3, MAX_VERSIONS_POOLED = 8;
  var D = null;                                   // discover.js's helpers (attach)
  var G = { byTrack: {}, groups: {}, key: '', asking: null };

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
  function reset() { G.byTrack = {}; G.groups = {}; G.key = ''; G.asking = null; }

  /* the rows to draw for these ids: a group stands at its first row, as its display track (the first of its tracks the list has when that one is absent); an id the hub didn't group
     stands as it is */
  function collapse(ids) {
    var seen = {};
    return ids.reduce(function (rows, id) {
      var g = G.byTrack[id];
      if (!g) { rows.push({ id: id, group: null }); return rows; }
      if (seen[g.id]) return rows;
      seen[g.id] = true;
      rows.push({ id: ids.indexOf(g.track) >= 0 ? g.track : id, group: g });
      return rows;
    }, []);
  }

  function title(trackId) { var t = M.track(trackId); return t ? t.title : ''; }
  function versionName(v) {
    var t = M.track(v.track), len = v.duration ? App.fmt.time(v.duration) : '';
    return (v.live ? 'Live: ' : '') + (t ? t.title : '') + (t && t.album ? ' · ' + t.album : '') + (len ? ' · ' + len : '');
  }
  function plural(n, one) { return n + ' ' + one + (n === 1 ? '' : 's'); }

  /* the control on a row with several versions; nothing for a song with one. `button` draws it as a button (the top result) */
  function opener(g, button) {
    if (!g || g.versions.length < 2) return '';
    return html`<button class="${button ? 'btn' : 'sg-open btn btn--quiet btn--sm'}" data-act="sg-open" data-song-group="${g.id}" aria-haspopup="dialog"
      aria-label="${plural(g.versions.length, 'version')} of ${title(g.track)}">${plural(g.versions.length, 'version')}</button>`;
  }
  function versionsBody(g) {
    var name = title(g.track);
    return html`<div class="cluster"><button class="btn btn--primary" data-act="sg-play" data-song-group="${g.id}" data-close>${icon('play')}Play best copy</button>
        <button class="btn" data-act="sg-sources" data-song-group="${g.id}">${icon('soulseek')}Sources for every version</button></div>
      <ul class="sg-versions" aria-label="Versions of ${name}">${g.versions.map(function (v) {
        return html`<li class="sg-version" data-version="${v.track}"><span class="sg-version__what ellipsis">${versionName(v)}</span>
          <button class="btn btn--quiet btn--sm" data-act="play-track" data-id="${v.track}" data-close aria-label="Play ${versionName(v)}">${icon('play')}Play</button>
          <button class="btn btn--quiet btn--sm" data-act="sg-version-sources" data-id="${v.track}" aria-label="Sources for ${versionName(v)}">${icon('soulseek')}Sources</button></li>`;
      })}</ul>`;
  }

  /* the studio version holding the best copy search already has; the shown track when none is known */
  function bestTrack(g, copyOf) {
    var best = null;
    g.versions.filter(function (v) { return !v.live; }).forEach(function (v) {
      [v.track].concat(v.releases).forEach(function (id) {
        var c = copyOf(id);
        if (c && (!best || D.quality(c.format) > D.quality(best.copy.format))) best = { id: id, copy: c };
      });
    });
    return best;
  }

  /* --- pooled sources: every version's copies in one list --- */
  var pool = null;
  function pooled(g) {
    var versions = g.versions.filter(function (v) { return !v.live; }).slice(0, MAX_VERSIONS_POOLED);
    var pk = pool = { group: g, versions: versions, filter: '', closed: false, stops: [], waiting: versions.slice(), running: 0,
      state: {} };
    versions.forEach(function (v) { pk.state[v.track] = { sources: null, youtube: null, done: false, error: null }; });
    function repaint() { if (!pk.closed && pk.sheet) { D.paint('srcrows', body(pk), pk.sheet.el); } }
    function next() {
      while (pk.running < LOOKUPS_AT_ONCE && pk.waiting.length) {
        (function (v) {
          pk.running += 1;
          var finished = false;
          function end() { if (!finished) { finished = true; pk.running -= 1; next(); } }
          pk.stops.push(D.watchSources(v.track, function (res) {
            var st = pk.state[v.track];
            if (res.error) { st.error = res.error; end(); } else { st.sources = res.sources; st.youtube = res.youtube; st.done = res.done; st.why = res.why; if (res.done) end(); }
            repaint();
          }));
        })(pk.waiting.shift());
      }
    }
    pk.sheet = App.openSheet({ title: 'sources for ' + title(g.track), wide: true, className: 'disc-sheet disc-picker',
      body: html`<div data-region="srcrows">${body(pk)}</div>`,
      foot: html`<button class="btn" data-close>Close</button>`,
      onClose: function () { pk.closed = true; pk.stops.forEach(function (s) { s(); }); } });
    next();
  }
  /* distinct copies: a peer's file once, a YouTube upload once per section and format */
  function copies(pk) {
    var seen = {}, out = [];
    pk.versions.forEach(function (v) {
      var st = pk.state[v.track];
      (st.sources || []).forEach(function (s) {
        var k = 's|' + s.peer + '|' + s.path;
        if (!seen[k]) { seen[k] = 1; out.push({ v: v, s: s, yt: false }); }
      });
      if (st.youtube) {
        var y = st.youtube, k = 'y|' + (y.path || '') + '|' + (y.section || '') + '|' + y.format;
        if (!seen[k]) { seen[k] = 1; out.push({ v: v, s: y, yt: true }); }
      }
    });
    /* quality first, then the hub's own order (its score) */
    return out.map(function (c, i) { return { c: c, i: i }; }).sort(function (a, b) {
      return D.quality(b.c.s.format) - D.quality(a.c.s.format) || (b.c.s.score || 0) - (a.c.s.score || 0) || a.i - b.i;
    }).map(function (x) { return x.c; });
  }
  function statusOf(st) {
    if (st.error) return 'service failure';
    if (!st.done) return 'waiting';
    return (st.sources && st.sources.length) || st.youtube ? 'found' : 'no match';
  }
  function body(pk) { return html`${bar(pk)}${rows(pk)}`; }
  function bar(pk) {
    var pills = [{ id: '', label: 'All versions' }].concat(pk.versions.map(function (v) { return { id: v.track, label: versionName(v) }; }));
    return html`<div class="disc-picker__bar"><span class="disc-picker__label" id="sg-filter-l">Show</span>
      <div class="cluster" role="group" aria-labelledby="sg-filter-l">${pills.map(function (p) {
        return ui.filterPill(p.label, { act: 'sg-filter', value: p.id, pressed: pk.filter === p.id });
      })}</div></div>`;
  }
  function rows(pk) {
    var shown = copies(pk).filter(function (c) { return !pk.filter || c.v.track === pk.filter; });
    var notes = pk.versions.filter(function (v) { return !pk.filter || v.track === pk.filter; }).map(function (v) {
      var s = statusOf(pk.state[v.track]);
      return s === 'found' ? '' : html`<p class="disc-note sg-status" role="status">${versionName(v)}: ${s === 'waiting' ? 'asking peers and YouTube' : s === 'no match' ? 'no copy matched this recording' : 'could not be checked just now, so a copy may exist'}</p>`;
    });
    return html`<div class="src-table disc-src" role="table" aria-label="Sources for ${title(pk.group.track)}">
      <div class="src-row src-row--head" role="row"><span role="columnheader">source</span><span role="columnheader">quality</span><span role="columnheader">version</span></div>
      ${shown.map(function (c, n) {
        var who = c.yt ? 'YouTube' : c.s.peer;
        return html`<div class="src-row" role="row"><span class="disc-src__peer" role="cell"><button class="src-row__peer" data-act="sg-use" data-song-group="${pk.group.id}" data-version="${c.v.track}" data-i="${n}"
          aria-label="Play from ${who}, ${D.fmt(c.s.format).label}, ${versionName(c.v)}">${icon(c.yt ? 'globe' : 'peer')}<span class="ellipsis">${who}</span></button></span>
          <span role="cell">${ui.qualityChip(c.s.format)}</span><span class="ellipsis" role="cell">${versionName(c.v)}</span></div>`;
      })}${notes}</div>`;
  }

  function openVersions(g) {
    App.openSheet({ title: 'versions of ' + title(g.track), className: 'disc-sheet', body: versionsBody(g), foot: html`<button class="btn" data-close>Close</button>` });
  }
  App.action('sg-open', function (el) { var g = G.groups[el.getAttribute('data-song-group')]; if (g) openVersions(g); });
  /* a song's menu (its "…", right-click, long press) offers the same sheet where the row's own control is hidden (phones) */
  App.hooks.trackVersions = function (id) {
    var g = G.byTrack[id];
    return g && g.versions.length > 1 ? [{ label: plural(g.versions.length, 'version'), icon: 'queue', run: function () { openVersions(g); } }] : [];
  };
  App.action('sg-version-sources', function (el) { App.closeTop(); App.hooks.sourcePicker(el.getAttribute('data-id')); });
  App.action('sg-play', function (el) {
    var g = G.groups[el.getAttribute('data-song-group')]; if (!g) return;
    var best = bestTrack(g, D.copyOf);
    if (best && best.id !== g.track) D.playCopy(best.id, best.copy); else D.play(g.track);
  });
  App.action('sg-sources', function (el) { var g = G.groups[el.getAttribute('data-song-group')]; if (!g) return; App.closeTop(); pooled(g); });
  App.action('sg-filter', function (el) {
    var pk = pool; if (!pk || pk.closed) return;
    pk.filter = el.getAttribute('data-value') || '';
    D.paint('srcrows', body(pk), pk.sheet.el);
  });
  App.action('sg-use', function (el) {
    var pk = pool; if (!pk) return;
    var shown = copies(pk).filter(function (c) { return !pk.filter || c.v.track === pk.filter; })[+el.getAttribute('data-i')];
    if (!shown) return;
    App.closeTop();
    D.playCopy(shown.v.track, shown.s);
  });

  App.songGroups = { attach: function (deps) { D = deps; }, sync: sync, reset: reset, collapse: collapse, opener: opener, group: function (id) { return G.byTrack[id] || null; } };
})();

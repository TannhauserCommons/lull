/* Listen along's rules (docs/context/listen-along.md, ADR-0106): what a room's snapshot may hold, how an invitation is
   written and read, the phrase two people compare, and where a guest's song should be now. room.js (the rooms
   themselves: encryption, the endpoint, the host and the guest) decides by these, and node tests them
   (tests/web/room-rules.test.mjs). Pure functions over plain values. */
(function (root) {
  'use strict';
  var R = {};

  R.VERSION = 1;
  R.MAX_ENTRIES = 300;          // songs a room shares at once
  R.WINDOW_BEHIND = 100;        // of a longer queue: this many before the playing song, the rest after it
  R.DRIFT_S = 0.5;              // a guest further than this from the host's position seeks to it
  R.CORRECT_EVERY_MS = 3000;    // and not more often than this, so a slow output is never chased
  R.COMPATIBLE_S = 3;           // a copy whose length differs from the shared one by more is another edit
  R.INVITE_TTL_S = 900;         // an invitation expires after 15 minutes
  R.LANDING = 'https://tannhausercommons.github.io/lull/listen';   // site/listen.html, where invitations point
  R.REF_HOST = 'https://listen.lullfm.workers.dev';                // a reference is the share host's path; any lull reads it on any https host
  R.STATES = ['playing', 'paused', 'buffering', 'idle'];

  /* ---------- verified public recordings ---------- */
  /* A song is shared by its share link's path and public ids (`/1/song/<artist>/<title>?al=&len=&it=&mb=`): names and
     public catalogue ids, never a hub's address, a file, a peer or a tag. `link` is what GET /api/share/track/{id}
     answered and `source` the page it found (songlink: the public catalogue lists it). Anything else is no reference:
     the room keeps the song's place and names nothing. */
  var REF = /^\/1\/song\/[^/?#]+\/[^/?#]+(\?[A-Za-z0-9=&%._~!*'()+-]*)?$/;
  R.refOf = function (share) {
    if (!share || share.source !== 'songlink' || typeof share.link !== 'string') return null;
    var u; try { u = new URL(share.link); } catch (e) { return null; }
    if (u.protocol !== 'https:') return null;
    var ref = u.pathname + u.search;
    return R.refOk(ref) ? ref : null;
  };
  R.refOk = function (ref) { return typeof ref === 'string' && ref.length <= 700 && REF.test(ref); };
  /* the address a hub opens a reference with (GET /api/open?link=) */
  R.refLink = function (ref) { return R.REF_HOST + ref; };
  /* the song's length in a reference (`len`, seconds), or null */
  R.refLength = function (ref) {
    var m = /[?&]len=(\d{1,5})(?:&|$)/.exec(ref || '');
    return m ? parseInt(m[1], 10) : null;
  };
  /* a copy of the same song in the length the room shares: within COMPATIBLE_S, or its length not known on one side */
  R.compatible = function (ref, haveSeconds) {
    var len = R.refLength(ref);
    return !len || !haveSeconds || Math.abs(len - haveSeconds) <= R.COMPATIBLE_S;
  };

  /* ---------- the snapshot the host publishes ---------- */
  /* the songs of a long queue a room shares: all of them, else MAX_ENTRIES around the playing one */
  R.windowOf = function (length, index) {
    if (length <= R.MAX_ENTRIES) return [0, length];
    var from = Math.min(Math.max(0, index - R.WINDOW_BEHIND), length - R.MAX_ENTRIES);
    return [from, from + R.MAX_ENTRIES];
  };
  /* build(host): { rev, entries: [{ id, ref|null }], active (entry id or null), state, pos (seconds at `clock`), clock
     (endpoint ms), listeners, adds } -> the plain object that is sealed */
  R.snapshot = function (h) {
    return {
      v: R.VERSION, rev: h.rev,
      entries: h.entries.map(function (e) { return { id: e.id, ref: e.ref || null }; }),
      active: h.active || null,
      state: R.STATES.indexOf(h.state) >= 0 ? h.state : 'idle',
      pos: Math.max(0, Math.round(h.pos * 1000) / 1000), clock: Math.round(h.clock),
      listeners: h.listeners | 0, adds: !!h.adds
    };
  };
  /* A snapshot as a guest reads it after opening it: checked whole, and rebuilt from the fields it knows, so nothing
     else the sender put in it is ever kept. null for anything that is not one. */
  R.read = function (x) {
    if (!x || typeof x !== 'object' || x.v !== R.VERSION) return null;
    if (!Number.isInteger(x.rev) || x.rev < 1 || !Array.isArray(x.entries) || x.entries.length > R.MAX_ENTRIES) return null;
    if (R.STATES.indexOf(x.state) < 0 || !isFinite(x.pos) || x.pos < 0 || x.pos > 86400 || !isFinite(x.clock)) return null;
    var seen = {}, entries = [];
    for (var i = 0; i < x.entries.length; i++) {
      var e = x.entries[i];
      if (!e || typeof e.id !== 'string' || !/^[A-Za-z0-9_-]{1,24}$/.test(e.id) || seen[e.id]) return null;
      if (e.ref != null && !R.refOk(e.ref)) return null;
      seen[e.id] = 1; entries.push({ id: e.id, ref: e.ref || null });
    }
    if (x.active != null && !seen[x.active]) return null;
    var listeners = Number.isInteger(x.listeners) && x.listeners >= 0 && x.listeners <= 99 ? x.listeners : 0;
    return { v: R.VERSION, rev: x.rev, entries: entries, active: x.active || null, state: x.state, pos: x.pos, clock: x.clock, listeners: listeners, adds: x.adds === true };
  };
  /* a snapshot is news when it is newer than the one a guest holds */
  R.newer = function (held, rev) { return Number.isInteger(rev) && rev > held; };

  /* where the song is at endpoint time `now` (ms): at the anchor while it isn't playing, else on from it */
  R.positionAt = function (snap, now) {
    return snap.state === 'playing' ? Math.max(0, snap.pos + (now - snap.clock) / 1000) : snap.pos;
  };
  /* what a guest's player does about a snapshot: load the active entry, set play or pause, or seek back to the host.
     local: { active (entry id loaded), pos, ready (the song is loaded and can seek), lastCorrection (ms), now (ms) } */
  R.plan = function (snap, local) {
    var at = R.positionAt(snap, local.now), playing = snap.state === 'playing';
    if (snap.active !== local.active) return { load: true, playing: playing, at: at, correct: false };
    // A paused or buffering host holds its anchor: a guest at another position seeks to it, at most once per CORRECT_EVERY_MS.
    var to = playing ? at : snap.pos;
    var drifted = local.ready && Math.abs(local.pos - to) > R.DRIFT_S && local.now - (local.lastCorrection || 0) >= R.CORRECT_EVERY_MS;
    return { load: false, playing: playing, at: to, correct: !!drifted };
  };

  /* ---------- the invitation ---------- */
  /* An invitation is a link to the landing page with everything in its fragment (which no server is ever sent): the
     room, a secret only this invitation has, the host's key for it and the endpoint. */
  function b64url(text) {
    var bytes = new TextEncoder().encode(text), bin = '';
    for (var i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
    return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
  }
  function unb64url(text) {
    var bin = atob(text.replace(/-/g, '+').replace(/_/g, '/'));
    var bytes = new Uint8Array(bin.length);
    for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    return new TextDecoder().decode(bytes);
  }
  var ID = /^[A-Za-z0-9_-]{16,64}$/;
  R.inviteLink = function (inv) {
    return R.LANDING + '#' + b64url(JSON.stringify({ v: R.VERSION, r: inv.room, s: inv.secret, k: inv.hostKey, u: inv.relay }));
  };
  /* what the listener pasted (the link, or only what follows its #) -> { room, secret, hostKey, relay } or { error } */
  R.readInvite = function (text) {
    text = String(text || '').trim();
    var at = text.indexOf('#'); if (at >= 0) text = text.slice(at + 1);
    var x; try { x = JSON.parse(unb64url(text)); } catch (e) { return { error: 'That isn\'t a listen-along invitation. It may have been cut short when it was copied.' }; }
    if (!x || x.v !== R.VERSION || !ID.test(x.r || '') || !ID.test(x.s || '') || typeof x.k !== 'string' || x.k.length < 80 || x.k.length > 120 || !/^[A-Za-z0-9_-]+$/.test(x.k)) {
      return { error: 'That isn\'t a listen-along invitation, or it is from a newer lull.' };
    }
    var relay = R.origin(x.u);
    if (!relay) return { error: 'The invitation names no room endpoint this lull can use.' };
    return { room: x.r, secret: x.s, hostKey: x.k, relay: relay };
  };
  /* an https origin (or a loopback http one, for tests) as text, else null */
  R.origin = function (text) {
    try {
      var u = new URL(text);
      var local = u.hostname === 'localhost' || u.hostname === '127.0.0.1' || u.hostname === '[::1]';
      if (u.protocol !== 'https:' && !(u.protocol === 'http:' && local)) return null;
      return u.username || u.password || (u.pathname !== '/' && u.pathname !== '') || u.search || u.hash ? null : u.origin;
    } catch (e) { return null; }
  };

  /* ---------- the phrase to compare ---------- */
  /* Four words from the first three bytes of the digest both sides computed over the invitation and both keys. The
     host asks the friend over another channel what they see: a different phrase means someone else holds the invitation. */
  var WORDS = ['amber', 'anchor', 'april', 'aspen', 'birch', 'bridge', 'cedar', 'cider', 'clover', 'coral', 'dawn', 'delta',
    'ember', 'fern', 'field', 'flint', 'frost', 'garnet', 'glade', 'harbor', 'hazel', 'heron', 'indigo', 'iris',
    'jade', 'juniper', 'kelp', 'lantern', 'lilac', 'linen', 'maple', 'marble', 'meadow', 'mist', 'moon', 'moss',
    'north', 'oak', 'olive', 'opal', 'orchid', 'otter', 'pearl', 'pine', 'plum', 'poppy', 'quartz', 'raven',
    'reed', 'river', 'sage', 'sand', 'silver', 'slate', 'sparrow', 'spruce', 'tide', 'topaz', 'velvet', 'violet',
    'willow', 'wren', 'yarrow', 'zephyr'];
  R.WORD_COUNT = WORDS.length;
  R.phrase = function (bytes) {
    var bits = (bytes[0] << 16) | (bytes[1] << 8) | bytes[2];
    return [bits >> 18, (bits >> 12) & 63, (bits >> 6) & 63, bits & 63].map(function (n) { return WORDS[n]; }).join(' ');
  };

  root.LullRoomRules = R;
  if (typeof module === 'object' && module.exports) module.exports = R;
})(typeof self !== 'undefined' ? self : this);

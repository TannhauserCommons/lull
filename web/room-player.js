/* room-player.js: a listen-along room's side of the player (docs/context/listen-along.md; room.js drives it). Loaded with
   the room, never at start. In a room the player is the host's (its queue and transport are the room's, sent as they
   change) or a guest's. A guest has no transport of its own: the public transport below refuses (roomLocked), and
   P.follow, which the room drives, is the only thing that moves it. Add to queue is a request to the host (app.js). */
(function () {
  'use strict';
  var App = window.App, M = App.data, P = App.player, E = P.engine(), ps = E.ps, out = E.out;

  /* a guest's transport refuses unless P.follow is the one asking */
  'play pause next prev seekFraction cycleRepeat setShuffle playList jumpTo playNext removeAt move clear startRadio retry trySoulseek useSource answerAsk'.split(' ').forEach(function (name) {
    var run = P[name];
    P[name] = function () {
      if (!roomLocked()) return run.apply(this, arguments);
      return name === 'startRadio' ? Promise.resolve(false) : false;      // callers chain .then() on a radio
    };
  });
  function roomLocked() {
    if (!ps.room || ps.room.role !== 'guest' || ps.room.applying) return false;
    App.toast('The host controls playback', { icon: 'info', group: 'room-locked' });
    return true;
  }
  /* stands in for a room's song this device has no copy of: it keeps the place and shows no name */
  var PLACEHOLDER = E.placeholder;
  function stop() { ps.playing = false; out.pause(); E.releaseNext(); E.stop(); }
  /* hooks: { add(trackIds) } for a guest */
  P.roomEnter = function (role, hooks) {
    if (ps.room) return false;
    E.endPlay('skipped');
    ps.room = { role: role, hooks: hooks || {}, prior: role === 'guest' ? E.savedPlayer() : null, applying: false };
    if (role === 'guest') {
      stop();
      M.absorb({ tracks: [{ id: PLACEHOLDER, title: 'A private song', artist: 'Not shared', album: '', albumId: '', artistId: '', duration: 0 }] });
      ps.queue = []; ps.index = 0; ps.radio = null; ps.shuffle = false; ps.repeat = 'off'; ps.context = { kind: 'queue', id: '', name: 'the room' };
      E.resetTrackState(); ps.status = 'idle';
      E.queueChanged();
    } else E.changed('mode');
    return true;
  };
  /* a guest's own queue comes back paused; a host stays where it is */
  P.roomLeave = function () {
    var room = ps.room, prior = room && room.prior; if (!room) return;
    ps.room = null;
    if (!prior) { E.changed('mode'); return; }
    stop();
    ps.shuffle = !!prior.shuffle; ps.repeat = prior.repeat || 'off';
    if (prior.queue && prior.queue.length) P.adopt(prior, false);
    else { ps.queue = []; ps.index = 0; ps.context = null; E.resetTrackState(); ps.status = 'idle'; E.queueChanged(); E.changed('mode'); }
  };
  /* a guest that lost the room pauses and never plays on by itself */
  P.roomHold = function () {
    if (!ps.room || ps.room.role !== 'guest' || !ps.playing) return;
    ps.playing = false; out.pause(); E.changed('play');
  };
  /* view: entries [{ id, trackId | null }] (null: no copy here), active (entry id), playing, at (seconds), correct (seek to at) */
  P.follow = function (view) {
    var room = ps.room; if (!room || room.role !== 'guest') return;
    room.applying = true;
    try {
      var byId = {};
      ps.queue.forEach(function (e) { if (e.roomId) byId[e.roomId] = e; });
      ps.queue = view.entries.map(function (x) {
        var e = byId[x.id], track = x.trackId || PLACEHOLDER;
        if (e && e.trackId === track) return e;
        e = E.entry(track, 'context'); e.roomId = x.id; e.unavailable = !x.trackId;
        return e;
      });
      var i = ps.queue.findIndex(function (e) { return e.roomId === view.active; }), target = ps.queue[i], nxt = E.next();
      if (target !== E.current() && nxt && nxt !== ps.queue[E.nextIndex(true)]) E.releaseNext();
      var key = view.active + '|' + ps.queue.map(function (e) { return e.roomId + ':' + e.trackId; }).join(',');     // announced only when it changes
      if (i < 0) { if (ps.playing) { ps.playing = false; out.pause(); } ps.index = Math.min(ps.index, Math.max(0, ps.queue.length - 1)); }
      else ps.index = i;
      if (room.key !== key) { room.key = key; E.queueChanged(); }
      if (i < 0) return;
      if (target !== E.current()) { E.load(i, { reason: 'skipped', at: view.at, autoplay: view.playing }); return; }
      if (target.unavailable) { ps.playing = view.playing; E.changed('play'); return; }
      if (view.playing !== ps.playing) {
        ps.playing = view.playing;
        if (view.playing) out.play().catch(E.playRefused); else out.pause();
        E.changed('play');
      }
      if (view.correct) P.seekFraction(view.at / (P.duration() || 1));
    } finally { room.applying = false; }
  };
  App.emit('room-player:ready');
})();

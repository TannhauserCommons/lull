/* Listen along: the rooms (docs/context/listen-along.md, ADR-0106). A host shares the player's actual queue and its
   position; friends who hold an invitation follow it on their own hubs, resolving each song from their own sources.

   - Nothing readable leaves a player. Each invitation carries a key only its holder can use; the host admits a guest
     after both compare a phrase over another channel, and seals the room's key to that guest alone. Snapshots, the
     guests' song requests and the grants are sealed (AES-GCM, with the room, epoch and revision as associated data) before
     they go through the hub's bridge to the room endpoint, which keeps ciphertext only.
   - A snapshot lists the queue as verified public references (R.refOf) or unnamed places, the playing entry, play, pause
     or buffering, and a position anchored to the endpoint's clock. The host publishes one per committed change; guests
     take the newest, drop stale ones, and catch up when their own source is ready. Guests never move the host.
   - The player's side is room-player.js (P.roomEnter, P.follow, P.roomHold, P.roomLeave).
   App.room: { view() }, and the store key `room` holds what the screen (screens/listen.js) draws. */
(function () {
  'use strict';
  var App = window.App, M = App.data, P = App.player, R = window.LullRoomRules, ps = P.state;
  var C = App.room = {};
  var subtle = window.crypto && window.crypto.subtle;
  var routeTor = false;         // the room being opened or held began on the hub's Tor proxy: every call says so, so a hub that lost the setting refuses instead of sending directly
  var S = null;                 // the room this device is in: host or guest; null when in none
  var ui = { phase: 'idle' };   // what the screen draws (App.store 'room')

  /* ---------- bytes and sealing ---------- */
  function utf(text) { return new TextEncoder().encode(text); }
  function randomBytes(n) { var b = new Uint8Array(n); crypto.getRandomValues(b); return b; }
  function b64(bytes) {
    var bin = ''; for (var i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
    return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
  }
  function unb64(text) {
    var bin = atob(String(text).replace(/-/g, '+').replace(/_/g, '/')), bytes = new Uint8Array(bin.length);
    for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    return bytes;
  }
  function join() {
    var n = 0, i; for (i = 0; i < arguments.length; i++) n += arguments[i].length;
    var out = new Uint8Array(n), at = 0;
    for (i = 0; i < arguments.length; i++) { out.set(arguments[i], at); at += arguments[i].length; }
    return out;
  }
  function sha256(bytes) { return subtle.digest('SHA-256', bytes).then(function (d) { return new Uint8Array(d); }); }
  function aesKey(raw) { return subtle.importKey('raw', raw, 'AES-GCM', false, ['encrypt', 'decrypt']); }
  /* iv (12 random bytes) then the ciphertext, as one base64url text; `aad` binds it to its room, epoch and place */
  function seal(key, plain, aad) {
    var iv = randomBytes(12);
    return subtle.encrypt({ name: 'AES-GCM', iv: iv, additionalData: utf(aad) }, key, plain)
      .then(function (ct) { return b64(join(iv, new Uint8Array(ct))); });
  }
  function open(key, sealed, aad) {
    var all = unb64(sealed);
    if (all.length < 29) return Promise.reject(new Error('short'));
    return subtle.decrypt({ name: 'AES-GCM', iv: all.slice(0, 12), additionalData: utf(aad) }, key, all.slice(12))
      .then(function (pt) { return new Uint8Array(pt); });
  }
  function keyPair() {
    return subtle.generateKey({ name: 'ECDH', namedCurve: 'P-256' }, true, ['deriveBits']).then(function (kp) {
      return subtle.exportKey('raw', kp.publicKey).then(function (raw) { return { priv: kp.privateKey, pub: b64(new Uint8Array(raw)) }; });
    });
  }
  /* the key two people share: ECDH of one's private and the other's public key, stretched with the invitation's secret
     as salt (which the endpoint never sees), so only a holder of the invitation can derive it */
  function pairKey(priv, theirPub, secret) {
    return subtle.importKey('raw', unb64(theirPub), { name: 'ECDH', namedCurve: 'P-256' }, false, [])
      .then(function (pub) { return subtle.deriveBits({ name: 'ECDH', public: pub }, priv, 256); })
      .then(function (bits) { return subtle.importKey('raw', bits, 'HKDF', false, ['deriveKey']); })
      .then(function (k) {
        return subtle.deriveKey({ name: 'HKDF', hash: 'SHA-256', salt: unb64(secret), info: utf('lull-room grant v1') }, k,
          { name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);
      });
  }
  function inviteId(secret) { return sha256(join(utf('lull-room invite '), unb64(secret))).then(b64); }
  /* the phrase both sides compute from the room, the invitation and both public keys */
  function phraseOf(room, id, hostKey, guestKey) {
    return sha256(join(utf('lull-room phrase|' + room + '|' + id + '|'), unb64(hostKey), unb64(guestKey))).then(R.phrase);
  }
  var gAad = function (room, member, epoch) { return 'grant|' + room + '|' + member + '|' + epoch; };
  var sAad = function (room, epoch, rev) { return 'state|' + room + '|' + epoch + '|' + rev; };
  var qAad = function (room) { return 'ask|' + room; };

  /* ---------- the endpoint, through this hub's bridge ---------- */
  var offsets = [];              // endpoint clock minus this device's, from the answers with the shortest round trips
  function sample(t, t0, t1) {
    if (!isFinite(t)) return;
    offsets.push({ rtt: t1 - t0, offset: t - (t0 + t1) / 2 });
    if (offsets.length > 8) offsets.shift();
  }
  function relayNow() {
    var best = offsets.reduce(function (a, o) { return !a || o.rtt < a.rtt ? o : a; }, null);
    return Date.now() + (best ? best.offset : 0);
  }
  C.clock = relayNow;
  /* o: { token, body, q, wait (a long read: its time says nothing of the clock), signal } -> { status, body } */
  function call(method, path, o) {
    o = o || {};
    var headers = {}, t0 = Date.now();
    if (o.token) headers['x-room-token'] = o.token;
    if (routeTor) headers['x-room-route'] = 'tor';
    if (o.body !== undefined) headers['Content-Type'] = 'application/json';
    return fetch(M.url('api/room/relay/' + path + (o.q ? '?' + o.q : '')), {
      method: method, headers: headers, credentials: 'same-origin', signal: o.signal, keepalive: !!o.keepalive,
      body: o.body === undefined ? undefined : JSON.stringify(o.body)
    }).then(function (res) {
      var t1 = Date.now();
      if (res.status === 204) { if (!o.wait) sample(parseFloat(res.headers.get('x-room-time')), t0, t1); return { status: 204, body: null }; }
      return res.json().then(null, function () { return {}; }).then(function (body) {
        if (!o.wait && body && typeof body.t === 'number') sample(body.t, t0, t1);
        if (res.status === 409 && body && body.error === 'route_changed') routeLost();
        return { status: res.status, body: body };
      });
    });
  }
  /* the hub no longer has the Tor proxy this room began on: stop here, sending nothing more, rather than go direct */
  function routeLost() {
    if (S) C.end(ROUTE_LOST, true);
  }
  var ROUTE_LOST = 'This hub\'s Tor proxy setting is gone, so the room was stopped on this device instead of connecting directly.';
  /* the error for a call the endpoint refused: a lost route is said as such, not as a generic refusal that would hide the warning */
  function refusal(res, text) { return new Error(res.status === 409 && res.body && res.body.error === 'route_changed' ? ROUTE_LOST : text); }
  var aborted = function (err) { return err && err.name === 'AbortError'; };
  var later = function (ms) { return new Promise(function (ok) { setTimeout(ok, ms); }); };
  /* a few quick samples, then one every 10 s, so the position anchor and the guest's reading share a clock */
  function keepClock(session) {
    var n = 0;
    (function again() {
      if (S !== session) return;
      call('GET', 'v1/rooms/' + session.room + '/state', { token: session.token, q: 'after=999999999999&wait=0', signal: session.abort.signal })
        .then(null, function () {}).then(function () { return later(n++ < 4 ? 400 : 10000); }).then(again);
    })();
  }

  /* ---------- songs: a share reference for a local song, and a local song for a reference ---------- */
  var gate = { busy: 0, queue: [] };
  function limited(task) {      // at most three of the hub's lookups at a time
    return new Promise(function (ok, fail) {
      function run() { gate.busy++; task().then(ok, fail).then(function () { gate.busy--; var n = gate.queue.shift(); if (n) n(); }); }
      if (gate.busy < 3) run(); else gate.queue.push(run);
    });
  }
  var refs = {};                // trackId -> reference text, or null (no verified public identity); absent: not asked yet
  var refAsks = {};
  /* resolves to the reference, null when the song has none, undefined when the hub could not say (asked again later) */
  function refFor(trackId) {
    if (trackId in refs) return Promise.resolve(refs[trackId]);
    return refAsks[trackId] || (refAsks[trackId] = limited(function () { return M.api('/api/share/track/' + encodeURIComponent(trackId)); })
      .then(function (share) { return (refs[trackId] = R.refOf(share)); }, function (err) {
        if (err.status >= 400 && err.status < 500) return (refs[trackId] = null);   // unknown to lull: no public identity
        return undefined;
      }).then(function (ref) { delete refAsks[trackId]; return ref; }));
  }
  var found = {}, finds = {};   // reference -> local track id or null; the pending ask
  function trackFor(ref) {
    if (ref in found) return Promise.resolve(found[ref]);
    return finds[ref] || (finds[ref] = limited(function () { return M.api('/api/open?link=' + encodeURIComponent(R.refLink(ref))); })
      .then(function (r) {
        var t = r && r.kind === 'track' ? M.track(r.id) : null;
        /* another edit of the song is no copy of it: it never fills the place (docs/context/listen-along.md) */
        return (found[ref] = t && R.compatible(ref, t.duration) ? t.id : null);
      }, function (err) { return err.status >= 400 && err.status < 500 ? (found[ref] = null) : undefined; })
      .then(function (id) { delete finds[ref]; return id; }));
  }

  /* ---------- what the screen draws ---------- */
  function publishUi(patch) {
    ui = Object.assign({}, ui, patch);
    App.store.set('room', ui);
  }
  /* pin: a room is about to open, so the route this hub sends on is fixed now for as long as the room lasts */
  function relayOrigin(pin) { return M.api('/api/room/endpoint').then(function (r) { if (pin) routeTor = !!r.proxy; return r.relay || null; }); }
  function entryGuard() {
    if (!App.flag('listen-along')) return 'Listen along isn\'t turned on for this hub.';
    if (S) return 'You are in a room already.';
    if (!subtle) return 'Listen along needs a secure page: open lull over https (or on localhost) to use it.';
    if (/^#\/classic(?:[/?]|$)/.test(location.hash)) return 'Close Classic mode first.';
    if (App.store.get('privateListening')) return 'Turn off Private listening first: nothing of a room is private from the people in it.';
    return null;
  }
  C.origin = R.origin;
  C.view = function () { return ui; };
  C.active = function () { return !!S; };

  /* ================================ the host ================================ */
  /* what the room shows of the queue before it opens: how many songs are named and how many are only places */
  C.preview = function (progress) {
    var from = R.windowOf(ps.queue.length, ps.index), list = ps.queue.slice(from[0], from[1]), done = 0;
    return Promise.all(list.map(function (e) { return refFor(e.trackId).then(function (r) { if (progress) progress(++done, list.length); return r; }); })).then(function (rs) {
      var songs = list.map(function (e, i) { var t = M.track(e.trackId) || {}; return { title: t.title || '', artist: t.artist || '', named: !!rs[i], played: from[0] + i < ps.index }; });
      return { songs: songs, named: songs.filter(function (s) { return s.named; }).length, total: ps.queue.length, shown: songs.length };
    });
  };

  C.start = function () {
    var why = entryGuard();
    if (why) return Promise.reject(new Error(why));
    publishUi({ phase: 'starting', role: 'host', error: null });
    return relayOrigin(true).then(function (relay) {
      if (!relay) throw new Error('Set a room endpoint first (Settings › or the field below).');
      var room = b64(randomBytes(16)), token = b64(randomBytes(24)), raw = randomBytes(32);
      return aesKey(raw).then(function (key) {
        return call('PUT', 'v1/rooms/' + room, { token: token }).then(function (res) {
          if (res.status !== 200) throw new Error(res.status === 0 || res.status === 502 ? 'The room endpoint isn\'t reachable.' : 'The room endpoint refused a new room (' + (res.body && res.body.error || res.status) + ').');
          S = { role: 'host', room: room, token: token, relay: relay, epoch: 1, raw: raw, key: key, rev: 0, members: {}, invites: {}, adds: false,
            sig: '', last: null, abort: new AbortController(), asked: {}, mv: 0, rn: 0, spoken: 0, connected: true, fails: 0 };
          P.roomEnter('host');
          hostLoops(S);
          keepClock(S);
          publishUi({ phase: 'live', role: 'host', error: null, relay: relay, invites: [], pending: [], guests: 0, adds: false, connected: true });
          touch();
        });
      });
    }).then(null, function (err) { S = null; publishUi({ phase: 'idle', error: err.message }); throw err; });
  };

  /* ---- publishing: one snapshot per committed change ---- */
  var pubTimer = 0, publishing = Promise.resolve(), refRetry = 0, retryTimer = 0;
  /* the host's writes to the endpoint (snapshots, grants, a new room key) run one at a time, so a snapshot is never sealed
     with a room key that is being replaced; the caller sees the task's own failure */
  function serial(task) {
    var run = publishing.then(task);
    publishing = run.then(null, function (e) { console.warn('Room update failed:', e); });
    return run;
  }
  function touch() { clearTimeout(pubTimer); pubTimer = setTimeout(function () { serial(publish).then(null, function () { retrySoon(); }); }, 40); }
  /* a write the endpoint did not take is tried again, so a pause or an edit is never left unsent */
  function retrySoon() {
    var s = S; if (!s || s.role !== 'host' || retryTimer) return;
    retryTimer = setTimeout(function () { retryTimer = 0; if (S === s) touch(); }, 2000);
  }
  App.on('player', function () { if (S && S.role === 'host') touch(); });
  /* a seek or any jump the events did not announce (a media key, Classic's hand-back): the clock notices */
  setInterval(function () {
    if (!S || S.role !== 'host' || !S.last) return;
    var predicted = R.positionAt(S.last, relayNow());
    if (Math.abs(ps.pos - predicted) > 0.4 && hostState() === S.last.state) touch();
  }, 1000);
  function hostState() {
    if (!ps.queue.length || !P.current()) return 'idle';
    var a = P.view().activity;
    return a === 'playing' ? 'playing' : a === 'loading' ? 'buffering' : 'paused';
  }
  function build() {
    var from = R.windowOf(ps.queue.length, ps.index), list = ps.queue.slice(from[0], from[1]);
    var entries = list.map(function (e) { return { id: e.uid, ref: refs[e.trackId] || null, trackId: e.trackId }; });
    var cur = ps.queue[ps.index];
    return { list: list, entries: entries, active: cur && list.indexOf(cur) >= 0 ? cur.uid : null };
  }
  /* the entries of the shared window the hub has not been asked about, nearest the playing one first */
  function unnamed(list, at) {
    return list.map(function (e, i) { return { e: e, d: Math.abs(i - at) }; })
      .filter(function (x) { return !(x.e.trackId in refs); })
      .sort(function (x, y) { return x.d - y.d; }).map(function (x) { return x.e; });
  }
  function publish() {
    var s = S; if (!s || s.role !== 'host') return;
    var w = build(), want = unnamed(w.list, Math.max(0, w.list.indexOf(ps.queue[ps.index]))).slice(0, 12);
    /* the songs nearest the playing one are named before the update goes, the rest as the hub answers; one it can't say yet is a place for now */
    return Promise.race([Promise.all(want.map(function (e) { return refFor(e.trackId); })), later(4000)])
      .then(function () {
        if (S !== s) return;
        var b = build(), snap = R.snapshot({ rev: s.rev + 1, entries: b.entries, active: b.active, state: hostState(), pos: ps.pos, clock: relayNow(),
          listeners: count(s), adds: s.adds });
        var sig = JSON.stringify([snap.entries, snap.active, snap.state, snap.listeners, snap.adds, s.epoch]);
        var moved = s.last && snap.state === s.last.state && Math.abs(ps.pos - R.positionAt(s.last, snap.clock)) > 0.4;
        if (!(s.last && sig === s.sig && !moved)) return send(s, snap, sig);
      }).then(function () {
        var left = unnamed(build().list, 0).length;
        /* asked again while the count shrinks; a hub that keeps failing is given up on after a few rounds, not asked forever */
        s.refMiss = left < (s.refLeft == null ? Infinity : s.refLeft) ? 0 : (s.refMiss || 0) + 1;
        s.refLeft = left;
        if (left && s.refMiss < 5 && !refRetry) refRetry = setTimeout(function () { refRetry = 0; touch(); }, 2000);
      });
  }
  /* the revision and what was sent are kept only when the endpoint took the snapshot; any other answer is tried again */
  function send(s, snap, sig) {
    return seal(s.key, utf(JSON.stringify(snap)), sAad(s.room, s.epoch, snap.rev)).then(function (sealed) {
      return call('PUT', 'v1/rooms/' + s.room + '/state', { token: s.token, body: { rev: snap.rev, epoch: s.epoch, sealed: sealed } });
    }).then(function (res) {
      if (S !== s) return;
      if (res.status === 200) { s.rev = snap.rev; s.sig = sig; s.last = snap; return; }
      if (res.status === 410 || res.status === 404) { C.end('The room endpoint dropped the room.'); return; }
      if (res.status === 409) s.rev++;     // the endpoint holds a newer revision (an answer was lost): go past it
      throw new Error('The room endpoint answered ' + res.status);
    });
  }
  function count(s) { return Object.keys(s.members).filter(function (m) { return s.members[m].admitted; }).length; }

  /* ---- guests coming and going ---- */
  /* the members poll is the host's heartbeat with the endpoint (and the Tor proxy before it): two misses in a row show */
  function hostLink(s, ok) {
    s.fails = ok ? 0 : (s.fails || 0) + 1;
    var connected = ok || s.fails < 2;
    if (connected !== s.connected) { s.connected = connected; publishUi({ connected: connected }); }
  }
  function hostLoops(s) {
    function backoff(err, n) { return aborted(err) || S !== s ? null : later(Math.min(8000, 1000 * Math.pow(2, n))); }
    (function members(n) {
      if (S !== s) return;
      call('GET', 'v1/rooms/' + s.room + '/members', { token: s.token, q: 'after=' + s.mv + '&wait=20', wait: true, signal: s.abort.signal }).then(function (res) {
        if (S !== s) return;
        if (res.status === 200) { hostLink(s, true); s.mv = res.body.v; reconcile(s, res.body.members || []); return members(0); }
        if (res.status === 204) { hostLink(s, true); return members(0); }
        if (res.status === 404 || res.status === 410) return C.end('The room endpoint dropped the room.');
        hostLink(s, false);
        return later(2000).then(function () { members(n + 1); });
      }, function (err) { if (!aborted(err) && S === s) hostLink(s, false); var w = backoff(err, n); if (w) w.then(function () { members(n + 1); }); });
    })(0);
    (function asks(n) {
      if (S !== s) return;
      call('GET', 'v1/rooms/' + s.room + '/requests', { token: s.token, q: 'after=' + s.rn + '&wait=20', wait: true, signal: s.abort.signal }).then(function (res) {
        if (S !== s) return;
        if (res.status === 200) { (res.body.items || []).forEach(function (it) { s.rn = Math.max(s.rn, it.n); heard(s, it); }); return asks(0); }
        if (res.status === 204) return asks(0);
        return later(2000).then(function () { asks(n + 1); });
      }, function (err) { var w = backoff(err, n); if (w) w.then(function () { asks(n + 1); }); });
    })(0);
  }
  function reconcile(s, list) {
    var ids = {};
    list.forEach(function (m) {
      ids[m.id] = 1;
      if (s.members[m.id]) { s.members[m.id].admitted = s.members[m.id].admitted || m.admitted; return; }
      var inv = s.invites[m.invite];
      if (!inv) { call('DELETE', 'v1/rooms/' + s.room + '/members/' + m.id, { token: s.token }); return; }   // claimed an invitation this room never made
      var mem = s.members[m.id] = { id: m.id, pub: m.pub, invite: m.invite, admitted: m.admitted, phrase: '', gk: null };
      inv.status = 'claimed';
      phraseOf(s.room, m.invite, inv.pub, m.pub).then(function (p) { mem.phrase = p; hostUi(s); });
    });
    Object.keys(s.members).forEach(function (id) {
      if (ids[id]) return;
      var gone = s.members[id]; delete s.members[id];
      if (s.invites[gone.invite]) s.invites[gone.invite].status = 'left';
      if (gone.admitted) serial(function () { return rekey(s); }).then(touch);    // one who has left still holds the room's key
    });
    hostUi(s); touch();
  }
  function hostUi(s) {
    if (S !== s) return;
    var now = Date.now();
    publishUi({
      invites: Object.keys(s.invites).map(function (id) { var i = s.invites[id]; return { id: id, link: i.link, status: i.status === 'waiting' && i.expires < now ? 'expired' : i.status, expires: i.expires }; }),
      pending: Object.keys(s.members).map(function (id) { return s.members[id]; }).filter(function (m) { return !m.admitted; }).map(function (m) { return { id: m.id, phrase: m.phrase }; }),
      guests: count(s), adds: s.adds
    });
  }
  C.invite = function () {
    var s = S; if (!s || s.role !== 'host') return Promise.reject(new Error('Open a room first.'));
    var secret = b64(randomBytes(16));
    return Promise.all([inviteId(secret), keyPair()]).then(function (a) {
      var id = a[0], pair = a[1];
      return call('PUT', 'v1/rooms/' + s.room + '/invites/' + id, { token: s.token, body: { ttl: R.INVITE_TTL_S } }).then(function (res) {
        if (res.status !== 200) throw refusal(res, res.status === 429 ? 'Too many invitations are open. Withdraw one first.' : 'The room endpoint refused an invitation.');
        s.invites[id] = { id: id, secret: secret, priv: pair.priv, pub: pair.pub, status: 'waiting', expires: Date.now() + R.INVITE_TTL_S * 1000,
          link: R.inviteLink({ room: s.room, secret: secret, hostKey: pair.pub, relay: s.relay }) };
        hostUi(s);
        return s.invites[id].link;
      });
    });
  };
  C.withdraw = function (id) {
    var s = S; if (!s || s.role !== 'host' || !s.invites[id]) return Promise.resolve();
    var members = Object.keys(s.members).filter(function (m) { return s.members[m].invite === id; });
    delete s.invites[id];
    return call('DELETE', 'v1/rooms/' + s.room + '/invites/' + id, { token: s.token }).then(function () {
      return Promise.all(members.map(function (m) { return C.remove(m); }));
    }).then(function () { hostUi(s); });
  };
  C.admit = function (id) {
    var s = S, m = s && s.members[id], inv = m && s.invites[m.invite];
    if (!m || !inv) return Promise.resolve();
    return pairKey(inv.priv, m.pub, inv.secret).then(function (gk) {
      m.gk = gk;
      return serial(function () {
        return seal(gk, s.raw, gAad(s.room, id, s.epoch)).then(function (sealed) {
          return call('PUT', 'v1/rooms/' + s.room + '/members/' + id + '/grant', { token: s.token, body: { epoch: s.epoch, sealed: sealed } });
        });
      });
    }).then(function (res) {
      if (res.status !== 200) throw refusal(res, 'The room endpoint refused the guest.');
      m.admitted = true; inv.status = 'admitted';
      hostUi(s); touch();
    });
  };
  C.remove = function (id) {
    var s = S; if (!s || s.role !== 'host') return Promise.resolve();
    var was = s.members[id]; delete s.members[id];
    return call('DELETE', 'v1/rooms/' + s.room + '/members/' + id, { token: s.token }).then(function () {
      return was && was.admitted ? serial(function () { return rekey(s); }) : null;
    }).then(function () { hostUi(s); touch(); });
  };
  /* a guest who left or was removed has the room's key: the others get a new one, and the next snapshot is sealed with it */
  function rekey(s) {
    s.epoch++; s.raw = randomBytes(32);
    return aesKey(s.raw).then(function (key) {
      s.key = key;
      return Promise.all(Object.keys(s.members).filter(function (id) { return s.members[id].admitted; }).map(function (id) {
        var m = s.members[id];
        return seal(m.gk, s.raw, gAad(s.room, id, s.epoch)).then(function (sealed) {
          return call('PUT', 'v1/rooms/' + s.room + '/members/' + id + '/grant', { token: s.token, body: { epoch: s.epoch, sealed: sealed } });
        }).then(function (res) {
          /* a guest the new key can't reach is removed rather than left on the old one */
          if (res.status !== 200) { delete s.members[id]; return call('DELETE', 'v1/rooms/' + s.room + '/members/' + id, { token: s.token }); }
        });
      }));
    });
  }
  C.setAdds = function (on) { var s = S; if (!s || s.role !== 'host') return; s.adds = !!on; hostUi(s); touch(); };

  /* ---- a guest asks for a song ---- */
  var ASKS_EACH = 50;       // songs one guest may have added in a room: a batch of 20 is fine, a flood is not
  function heard(s, item) {
    open(s.key, item.sealed, qAad(s.room)).then(function (bytes) {
      var ask = JSON.parse(new TextDecoder().decode(bytes)), from = String(item.member || '');
      /* the host's switch is read as each request arrives, never as it was when the guest asked */
      if (!s.adds || !s.members[from] || !s.members[from].admitted || !R.refOk(ask.ref) || !/^[A-Za-z0-9_-]{8,32}$/.test(String(ask.id))) return;
      var m = s.members[from];
      if (s.asked[ask.id] || (m.asks || 0) >= ASKS_EACH) return;
      s.asked[ask.id] = 1; m.asks = (m.asks || 0) + 1;
      return trackFor(ask.ref).then(function (id) { if (id && S === s && s.adds) P.addToQueue([id], { paused: true }); });
    }).then(null, function () { /* sealed under another room or epoch, or not a request: nothing to do */ });
  }

  /* ---- ending ---- */
  /* offline: stop on this device alone, with nothing sent to the endpoint (the route it needs is gone) */
  C.end = function (reason, offline) {
    var s = S; if (!s) return Promise.resolve();
    S = null; s.abort.abort();
    var gone = offline ? Promise.resolve() : s.role === 'host' ? call('DELETE', 'v1/rooms/' + s.room, { token: s.token }) : call('DELETE', 'v1/rooms/' + s.room + '/members/' + s.member, { token: s.token });
    P.roomLeave();
    publishUi({ phase: s.role === 'host' || !reason ? 'idle' : 'ended', role: null, error: offline ? reason : null, reason: reason || null, invites: [], pending: [], guests: 0, connected: true, phrase: '' });
    /* routeTor stays as it was: a call of this room still in flight must keep saying it was sent on Tor, so a hub without the
       proxy refuses it. The next room's start or claim sets it again before its first call. */
    return gone.then(null, function () {});
  };
  C.leave = C.end;

  /* ================================ the guest ================================ */
  /* what an invitation says, and whether this hub can join it: the endpoint must be the one this hub is set to */
  C.read = function (text) {
    var inv = R.readInvite(text);
    if (inv.error) return Promise.resolve(inv);
    return relayOrigin().then(function (mine) {
      return Object.assign(inv, { mine: mine, sameEndpoint: mine === inv.relay });
    }, function () { return { error: 'Couldn\'t ask this hub for its room endpoint.' }; });
  };
  /* the guest's first step: claim the invitation and wait for the host's yes. Nothing of this device's queue changes yet. */
  C.claim = function (inv) {
    var why = entryGuard();
    if (why) return Promise.reject(new Error(why));
    publishUi({ phase: 'claiming', role: 'guest', error: null, phrase: '' });
    var secret = inv.secret;
    return Promise.all([inviteId(secret), keyPair(), relayOrigin(true)]).then(function (a) {
      var id = a[0], pair = a[1];
      return call('POST', 'v1/rooms/' + inv.room + '/invites/' + id + '/claim', { body: { pub: pair.pub } }).then(function (res) {
        if (res.status === 404) throw new Error('This invitation was already used, has expired or was withdrawn. Ask for a new one.');
        if (res.status === 503) throw new Error('That room is full.');
        if (res.status !== 200) throw refusal(res, res.status === 502 || res.status === 0 ? 'The room endpoint isn\'t reachable.' : 'The room endpoint refused the invitation.');
        S = { role: 'guest', room: inv.room, relay: inv.relay, member: res.body.member, token: res.body.token, secret: secret, hostKey: inv.hostKey,
          priv: pair.priv, pub: pair.pub, epoch: 0, rev: 0, snap: null, abort: new AbortController(), connected: true, fails: 0, lastCorrection: 0, key: null, live: false, resolved: {} };
        return phraseOf(inv.room, id, inv.hostKey, pair.pub);
      });
    }).then(function (phrase) {
      var s = S; publishUi({ phase: 'waiting', phrase: phrase });
      keepClock(s);
      waitForGrant(s);
    }).then(null, function (err) { S = null; publishUi({ phase: 'idle', error: err.message }); throw err; });
  };
  function waitForGrant(s) {
    var started = Date.now();
    (function again(n) {
      if (S !== s) return;
      if (Date.now() - started > 10 * 60 * 1000) return C.end(), publishUi({ error: 'The host didn\'t let you in. Ask them for a new invitation.' });
      call('GET', 'v1/rooms/' + s.room + '/members/' + s.member + '/grant', { token: s.token, q: 'after=0&wait=20', wait: true, signal: s.abort.signal }).then(function (res) {
        if (S !== s) return;
        if (res.status === 200) return takeGrant(s, res.body).then(function () { publishUi({ phase: 'ready' }); });
        if (res.status === 204) return again(0);
        if (res.status === 410 || res.status === 404) return C.end(res.body && res.body.error === 'removed' ? 'removed' : 'ended');
        return later(2000).then(function () { again(n + 1); });
      }, function (err) { if (!aborted(err) && S === s) later(Math.min(8000, 1000 * Math.pow(2, n))).then(function () { again(n + 1); }); });
    })(0);
  }
  function takeGrant(s, grant) {
    return pairKey(s.priv, s.hostKey, s.secret).then(function (gk) {
      return open(gk, grant.sealed, gAad(s.room, s.member, grant.epoch)).then(function (raw) { s.gk = gk; return aesKey(raw); });
    }).then(function (key) { s.key = key; s.epoch = grant.epoch; });
  }
  /* the listener's yes (a tap, so the browser lets the audio start): their queue steps aside and the room's takes over */
  C.begin = function () {
    var s = S; if (!s || s.role !== 'guest' || !s.key || s.live) return;
    s.live = true;
    P.roomEnter('guest', { add: requestAdd });
    publishUi({ phase: 'following', connected: true, listeners: 0, adds: false });
    guestLoop(s);
    /* not while the endpoint is out of reach: a guest that holds must not be set playing again by its own clock */
    var tick = setInterval(function () { if (S !== s) clearInterval(tick); else if (s.connected) follow(s, false); }, 1000);
  };
  function guestLoop(s) {
    (function again(n) {
      if (S !== s) return;
      call('GET', 'v1/rooms/' + s.room + '/state', { token: s.token, q: 'after=' + s.rev + '&wait=20', wait: true, signal: s.abort.signal }).then(function (res) {
        if (S !== s) return;
        if (res.status === 200 || res.status === 204) {
          if (!s.connected) { s.connected = true; publishUi({ connected: true }); }
          s.fails = 0;
          return (res.status === 200 ? news(s, res.body) : Promise.resolve()).then(function () { again(0); });
        }
        if (res.status === 410) return C.end(res.body && res.body.error === 'removed' ? 'removed' : 'ended');
        if (res.status === 404) return C.end('ended');
        return lost(s, n);
      }, function (err) { if (!aborted(err)) lost(s, n); });
    })(0);
  }
  /* the endpoint can't be reached: a guest never plays on by itself, and asks again, patiently */
  function lost(s, n) {
    s.fails++;
    if (s.fails >= 2 && s.connected) { s.connected = false; P.roomHold(); publishUi({ connected: false }); }
    later(Math.min(8000, 1000 * Math.pow(2, n))).then(function () { if (S === s) guestLoop(s); });
  }
  function news(s, body) {
    var epoch = body.epoch, rev = body.rev;
    if (!Number.isInteger(rev) || !Number.isInteger(epoch) || !R.newer(s.rev, rev) && epoch <= s.epoch) return Promise.resolve();
    var key = epoch > s.epoch
      ? call('GET', 'v1/rooms/' + s.room + '/members/' + s.member + '/grant', { token: s.token, q: 'after=' + s.epoch + '&wait=5', wait: true, signal: s.abort.signal })
        .then(function (res) { return res.status === 200 ? takeGrant(s, res.body).then(function () { return s.key; }) : null; })
      : Promise.resolve(s.key);
    return key.then(function (k) {
      if (!k || epoch !== s.epoch) return;
      return open(k, body.sealed, sAad(s.room, epoch, rev)).then(function (bytes) {
        var snap = R.read(JSON.parse(new TextDecoder().decode(bytes)));
        /* stale, replayed from another revision, or not a snapshot: dropped; the key and AAD already bind room, epoch and rev */
        if (!snap || snap.rev !== rev || !R.newer(s.rev, snap.rev)) return;
        s.rev = snap.rev; s.snap = snap;
        publishUi({ listeners: snap.listeners, adds: snap.adds, state: snap.state });
        return follow(s, true);
      }, function () { /* not sealed for this room, epoch and revision */ });
    });
  }
  /* the songs the guest can play: each entry's reference found on this hub, the playing one and the next two first */
  function follow(s, fresh) {
    var snap = s.snap; if (!snap || S !== s || !s.live) return;
    var at = snap.entries.findIndex(function (e) { return e.id === snap.active; });
    var first = snap.entries.slice(Math.max(0, at), Math.max(0, at) + 3).filter(function (e) { return e.ref && !(e.ref in s.resolved); });
    if (fresh && first.length) {
      Promise.race([Promise.all(first.map(function (e) { return resolveFor(s, e.ref); })), later(8000)]).then(function () { apply(s); });
    } else apply(s);
    snap.entries.forEach(function (e) { if (e.ref && !(e.ref in s.resolved)) resolveFor(s, e.ref); });
  }
  function resolveFor(s, ref) {
    return trackFor(ref).then(function (id) { if (id !== undefined && S === s && !(ref in s.resolved)) { s.resolved[ref] = id; if (s.snap) apply(s); } return id; });
  }
  function apply(s) {
    var snap = s.snap; if (!snap || S !== s) return;
    var cur = ps.queue[ps.index], now = relayNow();
    /* a song the hub opened by its link has the link's own length, so the length the copy really has is checked once it plays:
       another edit never fills the place (docs/context/listen-along.md) */
    var playing = snap.entries.filter(function (e) { return e.id === snap.active; })[0];
    if (playing && playing.ref && s.resolved[playing.ref] && cur && cur.roomId === snap.active && ps.durationKnown && !R.compatible(playing.ref, P.duration())) {
      s.resolved[playing.ref] = null; found[playing.ref] = null;
    }
    var plan = R.plan(snap, { active: cur && cur.roomId, pos: ps.pos, ready: /^(library|streaming)$/.test(ps.status), lastCorrection: s.lastCorrection, now: now });
    var entries = snap.entries.map(function (e) { return { id: e.id, trackId: e.ref ? s.resolved[e.ref] || null : null }; });
    /* the playing entry waits for its song to be found rather than showing as unavailable while the hub looks */
    var wanted = snap.entries.filter(function (e) { return e.id === snap.active; })[0];
    if (wanted && wanted.ref && !(wanted.ref in s.resolved) && plan.load) return;
    if (plan.correct) s.lastCorrection = now;
    P.follow({ entries: entries, active: snap.active, playing: plan.playing, at: plan.at, correct: plan.correct });
  }
  /* a tap when the browser refused to start the audio by itself */
  C.nudge = function () { if (S && S.role === 'guest' && S.snap) { S.lastCorrection = 0; apply(S); } };

  /* ---- a guest's Add to queue ---- */
  function requestAdd(ids) {
    var s = S; if (!s || s.role !== 'guest' || !s.snap) return;
    if (!s.snap.adds) { App.toast('The host hasn\'t turned on guest additions for this room.', { icon: 'info', group: 'room-add' }); return; }
    ids.slice(0, 20).forEach(function (id) {
      var t = M.track(id);
      refFor(id).then(function (ref) {
        if (!ref) { App.toast('Only songs listed in a public catalogue can be added to a room.', { icon: 'info', group: 'room-add' }); return; }
        return seal(s.key, utf(JSON.stringify({ id: b64(randomBytes(9)), ref: ref })), qAad(s.room)).then(function (sealed) {
          return call('POST', 'v1/rooms/' + s.room + '/requests', { token: s.token, body: { sealed: sealed } });
        }).then(function (res) {
          App.toast(res.status === 200 ? 'Asked the host to add ' + (t ? t.title : 'a song') : 'The room didn\'t take that request.', { icon: 'queue', group: 'room-add', confirms: res.status === 200 });
        });
      });
    });
  }

  /* ---- leaving without being asked ---- */
  App.on('store', function (k) {
    if (S && String(k).indexOf('privateListening') >= 0 && App.store.get('privateListening')) {
      C.end(S.role === 'host' ? null : 'private');
      App.toast('Left the room: Private listening is on.', { icon: 'info' });
    }
  });
  window.addEventListener('pagehide', function () {
    var s = S; if (!s) return;
    var path = s.role === 'host' ? 'v1/rooms/' + s.room : 'v1/rooms/' + s.room + '/members/' + s.member;
    call('DELETE', path, { token: s.token, keepalive: true }).then(null, function () {});
  });
  App.emit('room:ready');
})();

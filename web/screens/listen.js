/* screens/listen.js: Listen along (/listen). Hosting a room shares the player's actual queue and position with invited
   friends; joining one follows a friend's. The rooms themselves are room.js (docs/context/listen-along.md); this page
   draws what it publishes in App.store 'room' and calls its App.room methods.
   Loaded on first use (App.needRoom), only on a hub with the listen-along flag on. A link from the invitation's landing
   page arrives as #/listen?invite=...: it is read, then the address is cleaned, so the secret in it is never kept in history. */
(function () {
  'use strict';
  var html = App.html, raw = App.raw, esc = App.esc, ui = App.ui, M = App.data, P = App.player, icon = App.icon, C = App.room;

  var lastSeen = '';
  var S = { endpoint: undefined, proxy: null, invite: null, error: '', preview: null, busy: false, copied: '', inviteText: '' };

  function room() { return App.store.get('room') || { phase: 'idle' }; }
  function say(error) { S.error = error || ''; App.refresh(); }
  /* run one step of a room: its failure shows as the page's sentence rather than a thrown error */
  function step(task) {
    S.busy = true; S.error = ''; App.refresh();
    return Promise.resolve().then(task).then(null, function (e) { S.error = e && e.message || 'That didn\'t work.'; }).then(function () { S.busy = false; loadEndpoint(); });
  }
  function loadEndpoint() { return M.api('/api/room/endpoint').then(function (r) { S.endpoint = r.relay || null; S.proxy = r.proxy || null; }, function () { S.endpoint = null; }).then(App.refresh); }

  /* ---------- the pieces ---------- */
  function sentence(text, kind) { return text ? html`<p class="lis-note${kind ? ' lis-note--' + kind : ''}" role="${kind === 'warn' ? 'alert' : 'status'}">${icon(kind === 'warn' ? 'warning' : 'info', null, 'ic-16')}<span>${text}</span></p>` : ''; }
  function toggle(id, label, help, on, act) {
    return html`<div class="lis-switch"><span id="${id}">${label}</span><p id="${id}-h" class="lis-help">${help}</p>
      <button type="button" class="switch" role="switch" aria-checked="${on ? 'true' : 'false'}" aria-labelledby="${id}" aria-describedby="${id}-h" data-act="${act}"></button></div>`;
  }
  /* what the endpoint can see of this hub: its address when sending directly, a Tor exit when a proxy is set */
  function routeNote() {
    var p = S.proxy;
    if (S.endpoint === undefined) return '';
    if (!p) return sentence('Direct: the room endpoint can see this hub\'s IP address and region. Add a Tor proxy under Room endpoint to hide them.', 'warn');
    if (!p.reachable) return sentence('This hub can\'t reach its Tor proxy at ' + p.address + ', so rooms will not connect. They never fall back to a direct connection.', 'warn');
    return sentence('Room traffic goes through the Tor proxy at ' + p.address + (p.link === 'failed' ? '. The last room call through it failed.' : p.link === 'ok' ? '. The last room call through it worked.' : '.') + ' The endpoint sees a Tor exit, not this hub.', p.link === 'failed' ? 'warn' : '');
  }
  function endpointForm() {
    return html`<form class="lis-form" data-act-submit="listen-endpoint">
      <label class="lis-label" for="lis-endpoint">Room endpoint</label>
      <p class="lis-help" id="lis-endpoint-h">The address of the room endpoint you or a friend run (docs/context/listen-along.md). It sees only sealed updates and never what is in them. Everyone in a room uses the same one.</p>
      <div class="lis-inline"><input id="lis-endpoint" name="endpoint" class="input" type="url" inputmode="url" autocomplete="off" spellcheck="false" placeholder="https://rooms.example.org" aria-describedby="lis-endpoint-h" value="${S.endpoint || ''}">
      </div>
      <label class="lis-label" for="lis-proxy">Tor proxy (optional)</label>
      <p class="lis-help" id="lis-proxy-h">The host and port of a Tor SOCKS5 proxy this hub can reach, such as 127.0.0.1:9050. Only room traffic uses it. Leave it empty to connect directly, which shows this hub's IP address to the endpoint. lull does not include Tor.</p>
      <div class="lis-inline"><input id="lis-proxy" name="proxy" class="input" inputmode="url" autocomplete="off" spellcheck="false" placeholder="127.0.0.1:9050" aria-describedby="lis-proxy-h" value="${S.proxy ? S.proxy.address : ''}">
      <button class="btn" type="submit" ${S.busy ? raw('disabled') : ''}>Save</button></div>${routeNote()}</form>`;
  }
  function previewList(p) {
    if (!p) return html`<p class="lis-help">Looking at your queue${S.looked ? ': ' + S.looked.done + ' of ' + S.looked.total + ' songs checked' : ''}…</p>`;
    if (!p.total) return html`<p class="lis-help">Your queue is empty. Play something first, then start a room.</p>`;
    var unnamed = p.shown - p.named;
    return html`<p class="lis-help">${p.named === p.shown ? 'Everything in your queue can be named in the room.' : p.named + ' of ' + p.shown + ' songs can be named in the room. ' + (unnamed === 1 ? 'The other one is only a place' : 'The other ' + unnamed + ' are only places') + ' in the queue: friends see an unavailable song there, never its name.'}${p.total > p.shown ? ' Only ' + p.shown + ' of your ' + p.total + ' songs are shared, around the one playing.' : ''}</p>
      <ol class="lis-songs">${p.songs.slice(0, 8).map(function (s) { return html`<li${s.named ? '' : raw(' class="is-unnamed"')}>${s.named ? html`<b>${s.title}</b> <span>${s.artist}</span>` : html`<span>A song only you can name</span>`}</li>`; })}${p.songs.length > 8 ? html`<li class="lis-more">and ${p.songs.length - 8} more</li>` : ''}</ol>`;
  }

  /* ---------- idle: start a room, or join one ---------- */
  function idle() {
    var priv = App.store.get('privateListening');
    var join = S.invite;
    var host = html`
      <section class="card lis-card" aria-labelledby="lis-host">${ui.labelRule('listen with friends', { id: 'lis-host' })}
        <p>Share what you're playing: your queue and where you are in the song, kept in step on your friends' own lull as it changes. They can't change your music.</p>
        ${priv ? sentence('Private listening is on. Turn it off to start or join a room.', 'warn') : ''}
        ${S.endpoint === undefined ? html`<p class="lis-help">Checking this hub…</p>` : S.endpoint ? html`
          <details class="lis-preview" open><summary>What the room will show</summary>${previewList(S.preview)}</details>
          <p class="lis-help">Friends see how many people are listening, never who. Their songs and names stay on their own hubs.</p>
          ${routeNote()}
          <div class="lis-actions"><button class="btn btn--primary" data-act="listen-start" ${S.busy || priv || !S.preview || !S.preview.total ? raw('disabled') : ''}>${icon('connect')}Start a room</button></div>` : sentence('Set a room endpoint to start or join a room.')}
      </section>`;
    var joinCard = html`
      <section class="card lis-card" aria-labelledby="lis-join">${ui.labelRule('join a friend', { id: 'lis-join' })}
        ${join ? joinPanel(join, priv) : html`<form class="lis-form" data-act-submit="listen-read">
          <label class="lis-label" for="lis-invite">Invitation</label>
          <p class="lis-help" id="lis-invite-h">Paste the invitation link your friend sent. Opening it from the link works too.</p>
          <div class="lis-inline"><input id="lis-invite" name="invite" class="input" autocomplete="off" spellcheck="false" aria-describedby="lis-invite-h" value="${S.inviteText}">
          <button class="btn" type="submit">Continue</button></div></form>`}
      </section>`;
    /* an invitation that was read is what this visit is for: its Join button comes first, not below the host's preview */
    return html`${join ? joinCard : host}${join ? host : joinCard}
      <section class="card lis-card" aria-labelledby="lis-where">${ui.labelRule('room endpoint', { id: 'lis-where' })}${endpointForm()}</section>`;
  }
  function joinPanel(inv, priv) {
    if (inv.error) return html`${sentence(inv.error, 'warn')}<div class="lis-actions"><button class="btn" data-act="listen-forget">Try another</button></div>`;
    if (!inv.sameEndpoint) {
      return html`${sentence('This invitation uses a different room endpoint from this hub\'s' + (inv.mine ? '' : ' (none is set)') + '. Set this hub\'s to ' + inv.relay + ' to join. Only do that if you trust whoever runs it.', 'warn')}
        <div class="lis-actions"><button class="btn" data-act="listen-adopt">Use ${inv.relay}</button><button class="btn btn--quiet" data-act="listen-forget">Cancel</button></div>`;
    }
    return html`${routeNote()}<p>Join a room? The host will confirm it is you with a short phrase before you're let in. Your own queue is set aside while you listen and comes back when you leave.</p>
      <div class="lis-actions"><button class="btn btn--primary" data-act="listen-claim" ${S.busy || priv ? raw('disabled') : ''}>Join the room</button><button class="btn btn--quiet" data-act="listen-forget">Cancel</button></div>`;
  }

  /* ---------- hosting ---------- */
  var LABEL = { waiting: 'Not opened yet', claimed: 'Opened: waiting for you to admit', admitted: 'Joined', left: 'Left', expired: 'Expired' };
  function hosting(r) {
    var invites = r.invites || [], pending = r.pending || [];
    return html`
      <section class="card lis-card" aria-labelledby="lis-live">${ui.labelRule('your room', { id: 'lis-live', end: (r.guests || 0) + (r.guests === 1 ? ' friend listening' : ' friends listening') })}
        ${r.connected === false ? sentence('Lost touch with the room endpoint. Friends are paused until it is back.', 'warn') : ''}
        <p>Your queue and position are shared as they change. You keep every control.</p>
        ${routeNote()}
        ${toggle('lis-adds', 'Let guests add songs', 'Friends you let in can add songs from public catalogues to the end of your queue. They can never skip, reorder or remove anything. Songs already added stay if you turn this off.', !!r.adds, 'listen-adds')}
        <div class="lis-actions"><button class="btn btn--danger" data-act="listen-end">End the room</button></div>
      </section>
      ${pending.length ? html`<section class="card lis-card" aria-labelledby="lis-pending">${ui.labelRule('waiting to join', { id: 'lis-pending' })}
        <p>Ask each friend, in a message or a call, which phrase they see. Only let in someone whose phrase matches exactly.</p>
        <ul class="lis-list">${pending.map(function (p) { return html`<li><span class="lis-phrase" aria-label="Phrase">${p.phrase || '…'}</span>
          <span class="lis-actions"><button class="btn btn--primary btn--sm" data-act="listen-admit" data-id="${p.id}" ${p.phrase ? '' : raw('disabled')}>It matches</button><button class="btn btn--sm" data-act="listen-remove" data-id="${p.id}">No match</button></span></li>`; })}</ul></section>` : ''}
      <section class="card lis-card" aria-labelledby="lis-inv">${ui.labelRule('invitations', { id: 'lis-inv' })}
        <p class="lis-help">Each invitation works once for 15 minutes. Send it by message, email or Discord, but compare the phrase somewhere else.</p>
        <ul class="lis-list">${invites.map(function (i, n) { return html`<li><span>Invitation ${n + 1}: ${LABEL[i.status] || i.status}</span>
          <span class="lis-actions">${i.status === 'waiting' ? html`<button class="btn btn--sm" data-act="listen-copy" data-id="${i.id}">${icon('copy', null, 'ic-16')}${S.copied === i.id ? 'Copied' : 'Copy link'}</button>` : ''}<button class="btn btn--quiet btn--sm" data-act="listen-withdraw" data-id="${i.id}">${i.status === 'admitted' ? 'Remove friend' : 'Withdraw'}</button></span></li>`; })}</ul>
        <div class="lis-actions"><button class="btn" data-act="listen-invite" ${S.busy ? raw('disabled') : ''}>${icon('plus')}New invitation</button></div>
      </section>`;
  }

  /* ---------- guest ---------- */
  function guest(r) {
    if (r.phase === 'claiming') return card('joining', html`<p>Joining…</p>`);
    if (r.phase === 'waiting') {
      return card('waiting for the host', html`<p>Tell your friend this phrase, over a message or a call. They let you in when it matches theirs.</p>
        <p class="lis-phrase lis-phrase--big" aria-label="Phrase">${r.phrase}</p>
        <div class="lis-actions"><button class="btn btn--quiet" data-act="listen-leave">Cancel</button></div>`);
    }
    if (r.phase === 'ready') {
      return card('you\'re in', html`<p>Your queue will be set aside and the room's queue will play here. When you leave, yours comes back paused.</p>
        <div class="lis-actions"><button class="btn btn--primary" data-act="listen-begin">${icon('play')}Start listening</button><button class="btn btn--quiet" data-act="listen-leave">Leave</button></div>`);
    }
    return card('listening along', html`${r.connected === false ? sentence('Lost touch with the room. Waiting to catch up.', 'warn') : ''}
      <p>${r.listeners ? r.listeners + (r.listeners === 1 ? ' friend' : ' friends') + ' listening.' : 'Following the host.'} Playback follows them: pausing and skipping are theirs.</p>
      ${r.adds ? html`<p class="lis-help">The host lets guests add songs. Use Add to queue on any song to ask.</p>` : ''}
      <div class="lis-actions"><button class="btn" data-act="listen-nudge">Tap if it isn't playing</button><button class="btn btn--quiet" data-act="listen-leave">Leave the room</button></div>`);
  }
  function card(label, body) { return html`<section class="card lis-card">${ui.labelRule(label)}${body}</section>`; }

  /* ---------- the page ---------- */
  function render() {
    var r = room(), body;
    if (r.phase === 'live' && r.role === 'host') body = hosting(r);
    else if (r.role === 'guest' && r.phase !== 'idle') body = guest(r);
    else if (r.phase === 'starting') body = card('opening the room', html`<p>Opening…</p>`);
    else body = html`${r.phase === 'ended' ? sentence(endedText(r.reason)) : ''}${idle()}`;
    return html`<div class="view__inner lis">${sentence(S.error || r.error, 'warn')}${body}</div>`;
  }
  function endedText(reason) {
    return reason === 'removed' ? 'The host removed you from the room.' : reason === 'private' ? 'You left the room because Private listening is on.' : 'The room ended. Your queue is back, paused.';
  }
  function mount(ctx) {
    var off = App.on('store', function (keys) {
      if (String(keys).indexOf('room') >= 0) {
        /* a room starting, ending or losing its endpoint changes what the proxy's status says */
        var r = room(), seen = r.phase + ':' + r.connected;
        if (seen !== lastSeen) { lastSeen = seen; loadEndpoint(); }
      }
      if (String(keys).indexOf('room') >= 0 || String(keys).indexOf('privateListening') >= 0) App.refresh();
    });
    ctx.onCleanup(off);
    /* the preview is of the queue as it is: a song played or added, or a room that ended, while this page is open changes it.
       Registered before the refresh return below: every refresh runs the cleanups and mounts again */
    ctx.onCleanup(App.on('player', function (k) { if (k === 'queue' || k === 'mode') loadPreview(); }));
    /* a form's Enter and its button are one thing: the action its data-act-submit names */
    ctx.on(ctx.el, 'submit', function (e) {
      var name = e.target.getAttribute && e.target.getAttribute('data-act-submit');
      if (!name) return;
      e.preventDefault(); if (forms[name]) forms[name](new FormData(e.target));
    });
    if (ctx.refresh) return;
    if (ctx.query.invite) {
      var text = S.inviteText = ctx.query.invite;
      App.go('/listen', { replace: true });
      C.read(text).then(function (inv) { S.invite = inv; App.refresh(); });
    }
    loadEndpoint();
    loadPreview();
  }
  var previewAsk = 0;
  function loadPreview() {
    if (C.active()) return;
    var ask = ++previewAsk; S.preview = null; S.looked = null;
    C.preview(function (done, total) { if (ask === previewAsk) { S.looked = { done: done, total: total }; App.refresh(); } }).then(function (p) { if (ask === previewAsk) { S.preview = p; App.refresh(); } },
      function () { if (ask === previewAsk) { S.preview = { songs: [], named: 0, total: 0, shown: 0 }; App.refresh(); } });
  }
  App.route('/listen', { render: render, mount: mount, nav: 'now', title: 'Listen along' });

  /* ---------- actions ---------- */
  var forms = {};
  App.action('listen-start', function () { step(C.start); });
  App.action('listen-end', function () { step(function () { return C.end(); }); });
  App.action('listen-leave', function () { step(function () { return C.leave(); }); });
  App.action('listen-begin', function () { C.begin(); });
  App.action('listen-nudge', function () { C.nudge(); });
  App.action('listen-adds', function (el) { C.setAdds(el.getAttribute('aria-checked') !== 'true'); });
  App.action('listen-invite', function () { step(function () { return C.invite().then(function (link) { return copy(link, ''); }); }); });
  App.action('listen-withdraw', function (el) { step(function () { return C.withdraw(el.getAttribute('data-id')); }); });
  App.action('listen-admit', function (el) { step(function () { return C.admit(el.getAttribute('data-id')); }); });
  App.action('listen-remove', function (el) { step(function () { return C.remove(el.getAttribute('data-id')); }); });
  App.action('listen-copy', function (el) {
    var id = el.getAttribute('data-id'), inv = (room().invites || []).filter(function (i) { return i.id === id; })[0];
    if (inv) copy(inv.link, id);
  });
  function copy(link, id) {
    return navigator.clipboard.writeText(link).then(function () {
      S.copied = id; App.refresh(); setTimeout(function () { S.copied = ''; App.refresh(); }, 2500);
    }, function () { S.error = 'Couldn\'t copy. Use Copy link again, or allow clipboard access.'; App.refresh(); });
  }
  App.action('listen-forget', function () { S.invite = null; S.inviteText = ''; App.refresh(); });
  App.action('listen-claim', function () { step(function () { return C.claim(S.invite).then(function () { S.invite = null; }); }); });
  App.action('listen-adopt', function () { step(function () { return save({ LULL_ROOM_RELAY: S.invite.relay }).then(function () { return C.read(S.inviteText); }).then(function (inv) { S.invite = inv; }); }); });
  forms['listen-read'] = function (f) {
    S.inviteText = String(f.get('invite') || '');
    C.read(S.inviteText).then(function (inv) { S.invite = inv; App.refresh(); });
  };
  forms['listen-endpoint'] = function (f) {
    var v = String(f.get('endpoint') || '').trim(), p = String(f.get('proxy') || '').trim(), changes = {};
    /* only what changed: a setting the hub's environment fixes is refused if sent again, and every save restarts the hub's services */
    if (v !== (S.endpoint || '')) changes.LULL_ROOM_RELAY = v || null;
    if (p !== (S.proxy ? S.proxy.address : '')) changes.LULL_ROOM_PROXY = p || null;
    step(function () { return Object.keys(changes).length ? save(changes) : undefined; });
  };
  /* the hub swaps its bridge while it restarts: what it names is read again until it is what was just saved */
  function settled(changes, tries) {
    return M.api('/api/room/endpoint').then(function (r) { return r; }, function () { return undefined; }).then(function (now) {
      var relay = now && (now.relay || null), proxy = now && (now.proxy ? now.proxy.address : null);
      var same = now && ('LULL_ROOM_RELAY' in changes ? relay === (changes.LULL_ROOM_RELAY ? C.origin(changes.LULL_ROOM_RELAY) : null) : true)
        && ('LULL_ROOM_PROXY' in changes ? proxy === (changes.LULL_ROOM_PROXY ? changes.LULL_ROOM_PROXY.toLowerCase() : null) : true);
      if (same || (tries || 0) >= 20) { if (now) { S.endpoint = relay; S.proxy = now.proxy || null; } App.refresh(); return; }
      return new Promise(function (ok) { setTimeout(ok, 750); }).then(function () { return settled(changes, (tries || 0) + 1); });
    });
  }
  /* changes: hub settings, null to clear. The hub refuses an invalid one and keeps the route it had. */
  function save(changes) {
    return M.api('/api/config', { method: 'PATCH', body: changes }).then(function () {
      App.toast('Saved. lull restarts its services to use it, which takes a moment.', { kind: 'ok', icon: 'refresh' });
      return settled(changes);
    });
  }
  App.emit('listen:ready');
})();

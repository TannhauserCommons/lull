/* lull's listen-along invitation page (docs/context/listen-along.md, ADR-0106). The invitation is the address's #
   part, which browsers never send to a server. This page reads it, takes it out of the address so it isn't kept in
   history or shared by accident, and hands it to the listener's own lull (its address kept in this browser only) or to
   the clipboard for pasting there. It makes no requests: its policy allows none. */
(function () {
  'use strict';
  var HUB_KEY = 'lull.hub';
  function $(id) { return document.getElementById(id); }
  function stored() { try { return localStorage.getItem(HUB_KEY); } catch (e) { return null; } }
  function keep(hub) { try { if (hub === null) localStorage.removeItem(HUB_KEY); else localStorage.setItem(HUB_KEY, hub); } catch (e) { /* private window */ } }
  /* an https origin (or a loopback http one) as text, else null: where the listener's lull lives */
  function origin(text) {
    try {
      var u = new URL(String(text).trim()), local = u.hostname === 'localhost' || u.hostname === '127.0.0.1' || u.hostname === '[::1]';
      if (u.protocol !== 'https:' && !(u.protocol === 'http:' && local)) return null;
      return u.origin;
    } catch (e) { return null; }
  }
  /* lull reads the invitation from its query, then cleans its own address */
  function there(hub, invite) { return hub + '/#/listen?invite=' + encodeURIComponent(invite); }

  /* another invitation opened in this tab: read it afresh (its fragment is cleared again on load) */
  window.addEventListener('hashchange', function () { location.reload(); });

  var invite = location.hash.replace(/^#/, '');
  if (invite) history.replaceState(null, '', location.pathname + location.search);
  if (!/^[A-Za-z0-9_-]{40,2000}$/.test(invite)) { $('none').hidden = false; return; }

  $('ready').hidden = false;
  var hub = origin(stored() || '');
  if (hub) {
    var go = $('open-there'); go.hidden = false; go.textContent = 'Open it in your lull at ' + new URL(hub).host;
    go.addEventListener('click', function () { location.href = there(hub, invite); });
    $('other-lull').hidden = false;
    $('other-lull').addEventListener('click', function () {
      keep(null); go.hidden = true; $('other-lull').hidden = true; $('hub-form').hidden = false; $('hub').focus();
    });
  } else $('hub-form').hidden = false;
  $('copy').addEventListener('click', function () {
    navigator.clipboard.writeText(location.origin + location.pathname + '#' + invite).then(
      function () { $('copied').textContent = 'Copied. Paste it in lull under Listen along.'; },
      function () { $('copied').textContent = 'Couldn\'t copy. Open it in your lull instead.'; });
  });
  $('hub-form').addEventListener('submit', function (e) {
    e.preventDefault();
    var h = origin($('hub').value);
    if (!h) { $('hub-error').textContent = 'Enter the address you open lull at, starting with https://.'; return; }
    keep(h); location.href = there(h, invite);
  });
})();

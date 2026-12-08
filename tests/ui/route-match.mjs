// How themes:check tells that the web UI is on the route it was asked to open. The router keeps a hash route's path and
// its query apart (App.current.path is '/search', App.current.query.q is 'velvet'), so each is compared on its own.
// Node's own modules only: tests/web runs without tests/ui's packages.

// { path, query } from a route as asked, e.g. '/search?q=velvet'; the query read as the router reads it
export function splitRoute(route) {
  const at = route.indexOf('?');
  return { path: at < 0 ? route : route.slice(0, at), query: Object.fromEntries(new URLSearchParams(at < 0 ? '' : route.slice(at + 1))) };
}

// whether the router's current { path, query } is `want` (splitRoute's): the same path, and every query value asked for.
// Self-contained: themes-check.mjs sends its source into the page, where App.current is read.
export function onRoute(current, want) {
  return !!current && current.path === want.path && Object.keys(want.query).every((k) => (current.query || {})[k] === want.query[k]);
}

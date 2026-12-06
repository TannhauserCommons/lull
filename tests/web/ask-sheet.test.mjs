// What an Ask sheet may still act on (LullRules.asksFor, web/player-rules.js): the entry that asked, and only while its
// fetch is the job that asked. Skip, Play best and a picked source all go through it.
// Run: node --test tests/web
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const R = require('../../web/player-rules.js');

test('the entry that asked, on the job that asked, is acted on', () => {
  assert.equal(R.asksFor({ uid: 'u1', job: 'job-7' }, 'u1', 'job-7'), true);
});

test('a revisited row has a new job: the old sheet acts on nothing', () => {
  assert.equal(R.asksFor({ uid: 'u1', job: 'job-8' }, 'u1', 'job-7'), false);
});

test('another entry of the same song is never acted on', () => {
  assert.equal(R.asksFor({ uid: 'u2', job: 'job-7' }, 'u1', 'job-7'), false);
  assert.equal(R.asksFor(undefined, 'u1', 'job-7'), false);
});

test('a sheet that named no job answers for its entry alone', () => {
  assert.equal(R.asksFor({ uid: 'u1', job: 'job-9' }, 'u1', null), true);
});

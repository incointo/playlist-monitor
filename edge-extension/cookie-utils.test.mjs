import test from 'node:test';
import assert from 'node:assert/strict';
import { filterYoutubeCookies, isYoutubeDomain } from './cookie-utils.js';

test('isYoutubeDomain accepts youtube.com and subdomains only', () => {
  assert.equal(isYoutubeDomain('youtube.com'), true);
  assert.equal(isYoutubeDomain('.youtube.com'), true);
  assert.equal(isYoutubeDomain('www.youtube.com'), true);
  assert.equal(isYoutubeDomain('MUSIC.YOUTUBE.COM'), true);
  assert.equal(isYoutubeDomain('notyoutube.com'), false);
  assert.equal(isYoutubeDomain('youtube.com.evil.example'), false);
  assert.equal(isYoutubeDomain('google.com'), false);
  assert.equal(isYoutubeDomain(''), false);
});

test('filterYoutubeCookies filters domains, expired, partitioned, control chars, and duplicates', () => {
  const now = 1_800_000_000;
  const cookies = filterYoutubeCookies([
    {
      domain: '.youtube.com',
      hostOnly: false,
      path: '/',
      secure: true,
      httpOnly: true,
      session: false,
      expirationDate: now + 3600.9,
      name: 'SID',
      value: 'synthetic-1',
    },
    // Duplicate key should be ignored
    {
      domain: 'youtube.com',
      hostOnly: false,
      path: '/',
      secure: true,
      httpOnly: false,
      session: false,
      expirationDate: now + 7200,
      name: 'SID',
      value: 'synthetic-duplicate',
    },
    // Host-only session cookie
    {
      domain: 'www.youtube.com',
      hostOnly: true,
      path: '/',
      secure: true,
      httpOnly: false,
      session: true,
      name: 'SESSION_ID',
      value: 'synthetic-session',
    },
    // Non-YouTube domain
    {
      domain: '.google.com',
      hostOnly: false,
      path: '/',
      secure: true,
      httpOnly: true,
      session: false,
      expirationDate: now + 3600,
      name: 'OTHER',
      value: 'nope',
    },
    // Expired
    {
      domain: '.youtube.com',
      hostOnly: false,
      path: '/',
      secure: true,
      httpOnly: false,
      session: false,
      expirationDate: now - 10,
      name: 'OLD',
      value: 'expired',
    },
    // Partitioned cookie
    {
      domain: '.youtube.com',
      hostOnly: false,
      path: '/',
      secure: true,
      httpOnly: false,
      session: false,
      expirationDate: now + 3600,
      name: 'PART',
      value: 'skip',
      partitionKey: { topLevelSite: 'https://example.com' },
    },
    // Control char in value
    {
      domain: '.youtube.com',
      hostOnly: false,
      path: '/',
      secure: true,
      httpOnly: false,
      session: false,
      expirationDate: now + 3600,
      name: 'BAD_VAL',
      value: 'line1\nline2',
    },
    // Whitespace/tab in name
    {
      domain: '.youtube.com',
      hostOnly: false,
      path: '/',
      secure: true,
      httpOnly: false,
      session: false,
      expirationDate: now + 3600,
      name: 'BAD\tNAME',
      value: 'x',
    },
    // Host-only cookie with stray leading dot normalizes cleanly
    {
      domain: '.studio.youtube.com',
      hostOnly: true,
      path: '/',
      secure: true,
      httpOnly: false,
      session: true,
      name: 'STUDIO',
      value: 'ok',
    },
  ], now);

  assert.equal(cookies.length, 3);
  assert.deepEqual(cookies[0], {
    domain: '.youtube.com',
    hostOnly: false,
    path: '/',
    secure: true,
    httpOnly: true,
    session: false,
    expirationDate: now + 3600,
    name: 'SID',
    value: 'synthetic-1',
  });
  assert.deepEqual(cookies[1], {
    domain: 'www.youtube.com',
    hostOnly: true,
    path: '/',
    secure: true,
    httpOnly: false,
    session: true,
    expirationDate: null,
    name: 'SESSION_ID',
    value: 'synthetic-session',
  });
  assert.equal(cookies[2].domain, 'studio.youtube.com');
  assert.equal(cookies[2].hostOnly, true);
});

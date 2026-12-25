'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const {loginCookieValue} = require('../../scripts/login_cookie');

test('the tools derive the cookie value the server derives', () => {
  // `rust/crates/app/server/src/login_cookie.rs` holds the same pair.
  assert.equal(loginCookieValue('k-1'), 'q7nt8ixxN6KZcLg2eoAzbi9hMR_Ogr7Wzszlpmzet98');
});

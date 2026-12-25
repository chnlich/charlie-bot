// The login cookie for a tool that puts it into a browser itself, derived as rust/crates/app/server/src/login_cookie.rs
// derives it. A tool that sends its own requests takes the access key as `Authorization: Bearer` and needs no cookie.
'use strict';

const {createHmac} = require('node:crypto');

exports.LOGIN_COOKIE_NAME = 'charliebot_access_key';
exports.loginCookieValue = (accessKey) =>
  createHmac('sha256', accessKey).update('charliebot login cookie').digest('base64url');

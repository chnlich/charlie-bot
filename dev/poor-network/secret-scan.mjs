// The credential and token patterns that a bench record text is checked against before its rep returns. This file is
// the only place a pattern is written: byte-records.mjs asks credentialClasses, and no other file carries a copy.
//
// A class names one shape of value, or the bench's own access key. Only the class name is ever reported, never the text
// it matched. The record texts are the only text the bench checks by pattern. The files of an evidence directory, the
// warm profiles' cache files included, are checked for the bench's own access key by its bytes (accessKeyFiles): a
// pattern is not run over them, since a product file's comments hold shapes such as "Bearer header".

import fs from 'node:fs';
import path from 'node:path';

import { parseAuthHeader } from './api.mjs';

const ACCESS_KEY_ENV = 'CHARLIEBOT_SERVE_AUTH_HEADER';

// A matcher for a class whose shape is one of the patterns.
const anyPattern = (...patterns) => (text) => patterns.some((pattern) => pattern.test(text));

// Each class is a name and a matcher of `(text, accessKey)`. The access key is the bench's own, from benchAccessKey.
const CLASSES = [
  // The Authorization header value. A bare `Bearer <token>` matches, and so does one with the header name in front.
  // `Basic <base64>` matches only with the header name in front, since a bare `Basic` is ordinary prose. The `Bearer`
  // scheme is matched with its capital B, as the header writes it; the header name and the scheme are matched in any
  // case in the header form.
  [
    'authorization-header',
    anyPattern(
      /\bBearer\s+[A-Za-z0-9._~+/-]+=*/,
      /\bauthorization:\s*(?:bearer|basic)\s+[A-Za-z0-9._~+/-]+=*/i,
    ),
  ],
  // The bench's access key: the exact value its ServerApi parses out of CHARLIEBOT_SERVE_AUTH_HEADER. The comparison is
  // the exact string in memory; the encoded forms of the key are not checked.
  ['charliebot-access-key', (text, accessKey) => text.includes(accessKey)],
  // A CharlieBot run token, as rust/crates/infra/core/src/run_token.rs signs it: `<payload>.<signature>`, both unpadded
  // base64url. The payload is compact key-sorted JSON, so it starts with `eyJ`. The signature is HMAC-SHA256, 32 bytes,
  // which is 43 base64url characters.
  ['charliebot-run-token', anyPattern(/\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]{43}(?![A-Za-z0-9_-])/)],
  ['github-token', anyPattern(/\b(?:gh[pousr]_|github_pat_)[A-Za-z0-9_]+/)],
  ['slack-token', anyPattern(/\bxox[bpas]-[A-Za-z0-9-]+/, /\bxapp-[A-Za-z0-9-]+/)],
  ['anthropic-key', anyPattern(/\bsk-ant-[A-Za-z0-9_-]+/)],
  ['aws-access-key-id', anyPattern(/\b(?:AKIA|ASIA)[A-Z0-9]{16}(?![A-Z0-9])/)],
];

// The bench's access key, through the parse ServerApi uses. A missing or empty header, or an empty key in it, throws:
// the check never skips.
function benchAccessKey() {
  const authHeader = process.env[ACCESS_KEY_ENV];
  if (!authHeader) {
    throw new Error(`${ACCESS_KEY_ENV} is unset or empty, so the credential check cannot run`);
  }
  const { accessKey } = parseAuthHeader(authHeader);
  if (accessKey === '') {
    throw new Error(`${ACCESS_KEY_ENV} carries an empty access key, so the credential check cannot run`);
  }
  return accessKey;
}

// The names of the classes `text` matches, in the order the classes are listed. An empty list means no class matches.
export function credentialClasses(text) {
  const accessKey = benchAccessKey();
  return CLASSES.filter(([, matches]) => matches(text, accessKey)).map(([name]) => name);
}

// The files under `dir`, at any depth and of any type, whose bytes hold the bench's access key: their paths relative to
// `dir`, sorted. Symbolic links are not followed. A missing `dir` throws; nothing is skipped.
export function accessKeyFiles(dir) {
  const needle = Buffer.from(benchAccessKey(), 'utf8');
  const holders = [];
  const visit = (current) => {
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const file = path.join(current, entry.name);
      if (entry.isDirectory()) {
        visit(file);
      } else if (entry.isFile() && fs.readFileSync(file).includes(needle)) {
        holders.push(path.relative(dir, file));
      }
    }
  };
  visit(dir);
  return holders.sort();
}

// Throws when a file under `dir` holds the bench's access key. The error names each such file, never the key.
export function assertNoAccessKeyFiles(dir) {
  const holders = accessKeyFiles(dir);
  if (holders.length > 0) {
    throw new Error(`${holders.length} file(s) under ${dir} hold the access key: ${holders.join(', ')}`);
  }
}

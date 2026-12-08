// The credential and token patterns that a bench record text is checked against before its rep returns. This file is
// the only place a pattern is written: byte-records.mjs asks credentialClasses, and no other file carries a copy.
//
// A class names one shape of value. Only the class name is ever reported, never the text it matched.

const CLASSES = [
  // The Authorization header value, `Bearer <token>` or `Basic <base64>`, with or without the header name in front. The
  // scheme is matched as the header writes it; the header name is matched in any case.
  [
    'authorization-header',
    [/\b(?:Bearer|Basic)\s+[A-Za-z0-9._~+/-]+=*/, /\bauthorization:\s*(?:bearer|basic)\s+[A-Za-z0-9._~+/-]+=*/i],
  ],
  // A CharlieBot run token, as rust/crates/infra/core/src/run_token.rs signs it: `<payload>.<signature>`, both unpadded
  // base64url. The payload is compact key-sorted JSON, so it starts with `eyJ`. The signature is HMAC-SHA256, 32 bytes,
  // which is 43 base64url characters.
  ['charliebot-run-token', [/\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]{43}(?![A-Za-z0-9_-])/]],
  ['github-token', [/\b(?:gh[pousr]_|github_pat_)[A-Za-z0-9_]+/]],
  ['slack-token', [/\bxox[bpas]-[A-Za-z0-9-]+/, /\bxapp-[A-Za-z0-9-]+/]],
  ['anthropic-key', [/\bsk-ant-[A-Za-z0-9_-]+/]],
  ['aws-access-key-id', [/\b(?:AKIA|ASIA)[A-Z0-9]{16}(?![A-Z0-9])/]],
];

// The names of the classes `text` matches, in the order the classes are listed. An empty list means no class matches.
export function credentialClasses(text) {
  return CLASSES.filter(([, patterns]) => patterns.some((pattern) => pattern.test(text))).map(([name]) => name);
}

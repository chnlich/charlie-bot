'use strict';
// ---------------------------------------------------------------------------
// CJK emphasis flanking: a delimiter run of * (one to three stars) next to a
// CJK character opens or closes as a reader expects. The flanking definitions
// are the markdown-cjk-friendly specification's (tats-u/markdown-cjk-friendly,
// specification.md): CommonMark's rules with CJK punctuation taken out of the
// punctuation class, and CJK characters allowed on the other side of a run.
// ---------------------------------------------------------------------------
// Marked 15 keeps CommonMark's flanking, so a closing ** after a full-width
// colon and before a Chinese character never closes. This module decides such
// runs. marked's emStrong calls cjkEmphasisToken through the tokenizer that
// markdown-renderer.js registers; a false answer hands the call to marked's
// stock tokenizer.
//
// Scope: a run with no CJK character on either side keeps marked's result. The
// rule touches only the * runs whose span has a CJK neighbour, so underscore
// runs, code spans, links and English text keep their present result. marked
// has already masked code spans and links in the source it scans for closers.
//
// web/templates/partials/chat_scripts.html loads this file before markdown-renderer.js.

// The switch: false makes every run take marked's stock result.
var ENABLE_CJK_EMPHASIS = true;

// CJK characters: the East Asian wide and fullwidth ranges, the CJK symbols and
// punctuation block from U+3001 to U+303F, the kana and bopomofo blocks,
// Hangul, and the CJK extension planes. The ideographic space U+3000 is
// whitespace and stays out. Emoji are left out. The spec's own test is the East
// Asian Width property, which a regular expression cannot read, so the ranges
// stand in for it.
const CJK_RE = /[\u1100-\u11FF\u2E80-\u2FFF\u3001-\u303F\u3041-\u33FF\u3400-\u4DBF\u4E00-\u9FFF\uA960-\uA97F\uAC00-\uD7FF\uF900-\uFAFF\uFE10-\uFE19\uFE30-\uFE6F\uFF00-\uFFEF\u{1B000}-\u{1B2FF}\u{20000}-\u{3FFFF}]/u;
const PUNCT_RE = /[\p{P}\p{S}]/u;
const WS_RE = /\s/u;

function isCjk(ch) {
  return ch !== '' && CJK_RE.test(ch);
}

// Non-CJK punctuation: a Unicode punctuation or symbol character that is not
// a CJK character. CJK punctuation counts as a CJK character.
function isPunct(ch) {
  return ch !== '' && PUNCT_RE.test(ch) && !isCjk(ch);
}

// The line's beginning and end count as whitespace.
function isEdge(ch) {
  return ch === '' || WS_RE.test(ch);
}

// The spec's left-flanking run: not followed by whitespace, and either not
// followed by non-CJK punctuation or preceded by whitespace, non-CJK
// punctuation or a CJK character.
function leftFlanking(prev, next) {
  return !isEdge(next) && (!isPunct(next) || isEdge(prev) || isPunct(prev) || isCjk(prev));
}

// The spec's right-flanking run: the mirror of leftFlanking.
function rightFlanking(prev, next) {
  return !isEdge(prev) && (!isPunct(prev) || isEdge(next) || isPunct(next) || isCjk(next));
}

// The code point before index i of text. marked passes prevChar as one code
// unit, so an astral character before an opener reads as a non-CJK unit.
function charBefore(text, i) {
  return i <= 0 ? '' : [...text.slice(Math.max(0, i - 2), i)].at(-1);
}

function charAfter(text, i) {
  const cp = text.codePointAt(i);
  return cp === undefined ? '' : String.fromCodePoint(cp);
}

// The emStrong result for the run at the start of src, with the CJK flanking
// rule; false when the run has no CJK neighbour, so marked's stock answers.
// tokenizer is marked's tokenizer (this in emStrong), masked is marked's
// masked source with the same length as src, and prev is the char before src.
function cjkEmphasisToken(tokenizer, src, masked, prev) {
  if (!ENABLE_CJK_EMPHASIS || src[0] !== '*') return false;
  const open = /^\*+/.exec(src)[0].length;
  if (open > 3) return false;
  const afterOpen = charAfter(src, open);
  if (!leftFlanking(prev, afterOpen)) return false;

  // cjk: a CJK neighbour of the opener or of a run scanned so far.
  let cjk = isCjk(prev) || isCjk(afterOpen);
  const body = masked.slice(masked.length - src.length + open);
  // delims: the opener's stars less the closers so far; mids: stars of
  // mod-3 runs skipped as CommonMark rule 9 and 10 requires.
  let delims = open;
  let mids = 0;
  const runs = /\*+/g;
  let match;
  while ((match = runs.exec(body)) !== null) {
    const at = match.index;
    const len = match[0].length;
    const before = charBefore(body, at);
    const after = charAfter(body, at + len);
    cjk = cjk || isCjk(before) || isCjk(after);
    const canClose = rightFlanking(before, after);
    if (!canClose) {
      if (leftFlanking(before, after)) delims += len;
      continue;
    }
    if (leftFlanking(before, after) && open % 3 && !((open + len) % 3)) {
      mids += len;
      continue;
    }
    delims -= len;
    if (delims > 0) continue;
    if (!cjk) return false;
    const used = Math.min(len, len + delims + mids);
    const raw = src.slice(0, open + at + used);
    if (Math.min(open, used) % 2) {
      const text = raw.slice(1, -1);
      return { type: 'em', raw, text, tokens: tokenizer.lexer.inlineTokens(text) };
    }
    const text = raw.slice(2, -2);
    return { type: 'strong', raw, text, tokens: tokenizer.lexer.inlineTokens(text) };
  }
  // No closer. A CJK neighbour leaves the run literal; the stock result
  // would pair it by CommonMark's rule, which this rule replaces here.
  return cjk ? undefined : false;
}

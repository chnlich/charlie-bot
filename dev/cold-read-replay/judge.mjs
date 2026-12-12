// The verdict of web-reply cold-read answers, as the web_reply rounds give it (rust/crates/features/web_reply/src/
// reply_rounds.rs `read_findings`). A read holds the reply on each finding: the codes its CODES line lists, and
// each reading of questions 2 to 6 that is not a none verdict. The rules mirror `cold_read_answer` and
// `cold_read_shorthand` in rust/crates/runtime/tasks/src; a change there changes this file too.
//
// Usage: node judge.mjs <answer-file>...  where each file is named <case>.<sample>.answer.
// It prints one JSON line per answer and a summary per case. The summary's first figure is question 6, the rule-wording
// and undo check; the other questions are reported beside it. Exit 1 when an answer does not have the reply shape (a
// missing numbered reading, a missing or unnamed CODES line, or a none reading beside a finding of the same question).

import { readFileSync } from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const QUESTION_COUNT = 6;
const NONE_WORDS = ['none', 'no', '无', '没有', '无问题', '没有问题'];
const VERDICT_END = new Set(['\n', '.', '!', '?', '。', '！', '？', ';', '；', ':', '：']);
const CONTRAST_OPENERS = ['但', '不过', '然而', '可是', '只是', '除了'];
const ENGLISH_CONTRAST_OPENERS = ['but', 'however', 'except', 'though', 'although'];
const CODES_LABEL = 'CODES:';
const LIST_SEPARATORS = new Set([',', '，', '、', ';', '；']);
const REASON_OPENERS = new Set(['(', '（']);
const REASON_CLOSERS = new Set([')', '）']);
const QUOTE_MARKS = new Set(['"', "'", '`', '“', '”', '‘', '’', '「', '」', '『', '』']);
const LABEL_MARKUP = /^[\s*`>]+/u;

class ShapeError extends Error {}

const codePoints = (text) => Array.from(text);
const isAlnum = (ch) => ch !== undefined && /[\p{L}\p{N}]/u.test(ch);
const isWhitespace = (ch) => /\s/u.test(ch);
const isAsciiWord = (word) => /^[\x00-\x7f]+$/u.test(word);

// Rust's `is_punctuation`: ASCII punctuation, and the general, CJK and full-width punctuation blocks.
function isPunctuation(ch) {
  const cp = ch.codePointAt(0);
  return (
    (cp >= 0x21 && cp <= 0x2f) ||
    (cp >= 0x3a && cp <= 0x40) ||
    (cp >= 0x5b && cp <= 0x60) ||
    (cp >= 0x7b && cp <= 0x7e) ||
    (cp >= 0x2010 && cp <= 0x205e) ||
    (cp >= 0x3000 && cp <= 0x303f) ||
    (cp >= 0xff01 && cp <= 0xff0f) ||
    (cp >= 0xff1a && cp <= 0xff20) ||
    (cp >= 0xff3b && cp <= 0xff40) ||
    (cp >= 0xff5b && cp <= 0xff65)
  );
}

// Whether the first code points of `text` equal `word`, ASCII letters in any case.
function headEquals(text, word) {
  const head = codePoints(text).slice(0, codePoints(word).length).join('');
  return head.length === word.length && head.toLowerCase() === word.toLowerCase();
}

// Rust's `starts_with_word`: `word` opens `text` and no letter or digit follows it.
function startsWithWord(text, word) {
  const chars = codePoints(text);
  const n = codePoints(word).length;
  return headEquals(text, word) && !isAlnum(chars[n]);
}

function opensContrast(reason) {
  return (
    CONTRAST_OPENERS.some((opener) => reason.startsWith(opener)) ||
    ENGLISH_CONTRAST_OPENERS.some((opener) => startsWithWord(reason, opener))
  );
}

// Rust's `none_word_reads`.
function noneWordReads(clause, word) {
  if (!headEquals(clause, word)) return false;
  const rest = codePoints(clause).slice(codePoints(word).length);
  if (rest.length === 0) return true;
  if (isAlnum(rest[0])) return false;
  const firstAlnum = rest.findIndex(isAlnum);
  const cut = firstAlnum === -1 ? rest.length : firstAlnum;
  const gap = rest.slice(0, cut).join('');
  const reason = rest.slice(cut).join('').replace(/^\s+/u, '');
  if (isAsciiWord(word)) {
    const marked = codePoints(gap).some((ch) => !isWhitespace(ch));
    if (!(marked || startsWithWord(reason, 'because'))) return false;
    if (word.toLowerCase() === 'no' && gap.includes(',')) return false;
  }
  return !opensContrast(reason);
}

function isNoneClause(clause) {
  const trimmed = clause.trim();
  return NONE_WORDS.some((word) => noneWordReads(trimmed, word));
}

function verdictClause(text) {
  let end = 0;
  for (const ch of text) {
    if (VERDICT_END.has(ch)) break;
    end += ch.length;
  }
  return text.slice(0, end);
}

// Rust's `is_none_verdict`: the first clause, or the clause after a label colon.
function isNoneVerdict(text) {
  const clause = verdictClause(text);
  if (isNoneClause(clause)) return true;
  const after = text.slice(clause.length);
  if (after.startsWith(':') || after.startsWith('：')) {
    return isNoneClause(verdictClause(after.slice(1).replace(/^\s+/u, '')));
  }
  return false;
}

function plainLine(line) {
  return line.replace(/[*`]/g, '').trim().replace(/^>+/, '').trim();
}

// Rust's `label_rest`: the text after the label `(n)`, `（n）`, `n.` or `n、`, markup removed, or null.
function labelRest(line, n) {
  const body = line.replace(LABEL_MARKUP, '');
  for (const label of [`(${n})`, `（${n}）`, `${n}.`, `${n}、`]) {
    if (body.startsWith(label)) return body.slice(label.length).replace(LABEL_MARKUP, '');
  }
  return null;
}

// Rust's `parse_readings`: each numbered line opens a reading, and an unnumbered line joins the reading before it.
function parseReadings(answer) {
  const readings = Array.from({ length: QUESTION_COUNT }, () => []);
  let active = null;
  for (const line of answer.split('\n')) {
    let labelled = null;
    for (let index = 0; index < QUESTION_COUNT && labelled === null; index++) {
      const found = labelRest(line, index + 1);
      if (found !== null) labelled = { index, rest: found };
    }
    const plain = plainLine(line);
    if (labelled !== null) {
      readings[labelled.index].push(plainLine(labelled.rest).replace(/^[:：.]+/u, '').trim());
      active = [labelled.index, readings[labelled.index].length - 1];
    } else if (active !== null && plain !== '') {
      readings[active[0]][active[1]] += `\n${plain}`;
    }
  }
  readings.forEach((question, index) => {
    if (question.length === 0) throw new ShapeError(`no numbered reading for question ${index + 1}`);
  });
  return readings;
}

// Rust's `findings_of`: a none reading reports nothing; a none reading beside a finding of the same question conflicts.
function findingsOf(readings) {
  return readings.map((question, index) => {
    const findings = [];
    let noneCount = 0;
    for (const reading of question) {
      const withoutTrailing = reading.trim().replace(/\.+$/u, '').trim();
      if (withoutTrailing === '' || isNoneVerdict(withoutTrailing)) {
        noneCount += 1;
      } else {
        findings.push(withoutTrailing);
      }
    }
    if (noneCount > 0 && findings.length > 0) {
      throw new ShapeError(`question ${index + 1} has a none reading beside a finding`);
    }
    return findings;
  });
}

// Rust's `lists_no_codes`: the first token is a none word, and the word ends the value or is followed by a mark or
// space.
function listsNoCodes(value) {
  return NONE_WORDS.some((word) => {
    if (!headEquals(value, word)) return false;
    const next = codePoints(value).slice(codePoints(word).length)[0];
    return next === undefined || isWhitespace(next) || isPunctuation(next);
  });
}

// Rust's `split_fragments`: the value cut at each list separator outside every bracket, or null when a bracket is open.
function splitFragments(value) {
  const fragments = [];
  let current = '';
  let depth = 0;
  for (const ch of codePoints(value)) {
    if (REASON_OPENERS.has(ch)) {
      depth += 1;
    } else if (REASON_CLOSERS.has(ch)) {
      depth = Math.max(0, depth - 1);
    } else if (depth === 0 && LIST_SEPARATORS.has(ch)) {
      fragments.push(current);
      current = '';
      continue;
    }
    current += ch;
  }
  if (depth > 0) return null;
  fragments.push(current);
  return fragments;
}

// Rust's `term_of`: the text before the fragment's reason, without its final stop and the quote marks around it.
function termOf(fragment) {
  const chars = codePoints(fragment);
  const opener = chars.findIndex((ch) => REASON_OPENERS.has(ch));
  let term = (opener === -1 ? chars : chars.slice(0, opener)).join('').trim();
  term = term.replace(/[.。]+$/u, '').trim();
  const unquoted = codePoints(term);
  while (unquoted.length > 0 && QUOTE_MARKS.has(unquoted[0])) unquoted.shift();
  while (unquoted.length > 0 && QUOTE_MARKS.has(unquoted[unquoted.length - 1])) unquoted.pop();
  term = unquoted.join('').trim();
  return term === '' ? null : term;
}

// Rust's `codes_of`: the terms the CODES line lists; [] when it lists none.
function codesOf(text) {
  let value = null;
  for (const line of text.split('\n')) {
    const plain = line.replace(/[*`]/g, '');
    const at = plain.replace(/[a-z]/g, (ch) => ch.toUpperCase()).indexOf(CODES_LABEL);
    if (at !== -1) {
      value = plain.slice(at + CODES_LABEL.length);
      break;
    }
  }
  if (value === null) throw new ShapeError('the answer has no CODES line');
  const trimmed = value.trim();
  if (listsNoCodes(trimmed)) return [];
  const fragments = splitFragments(trimmed);
  if (fragments === null) throw new ShapeError('a CODES bracket never closes');
  const terms = fragments.map(termOf).filter((term) => term !== null);
  if (terms.length === 0) throw new ShapeError('the CODES line names no term');
  return terms;
}

// The findings of one answer by question: question 1 is its CODES line, questions 2 to 6 are their readings.
export function verdictOf(answer) {
  const readings = parseReadings(answer);
  const codes = codesOf(readings[0].join('\n'));
  const perQuestion = findingsOf(readings);
  const findings = [codes, ...perQuestion.slice(1)];
  return {
    held: findings.some((list) => list.length > 0),
    rule_wording: findings[QUESTION_COUNT - 1].length > 0,
    findings: Object.fromEntries(findings.map((list, index) => [`q${index + 1}`, list])),
  };
}

function emptyEntry() {
  return {
    n: 0,
    shape: 0,
    held: 0,
    rule: 0,
    other: 0,
    perQuestion: Array(QUESTION_COUNT).fill(0),
    examples: new Map(),
  };
}

function main(files) {
  const lines = [];
  const summary = new Map();
  let shapeFailures = 0;
  for (const file of files) {
    const base = path.basename(file, '.answer');
    const [caseName, sample] = base.split('.');
    const entry = summary.get(caseName) ?? emptyEntry();
    summary.set(caseName, entry);
    entry.n += 1;
    let record;
    try {
      record = { case: caseName, sample, shape_ok: true, ...verdictOf(readFileSync(file, 'utf8')) };
    } catch (error) {
      if (!(error instanceof ShapeError)) throw error;
      shapeFailures += 1;
      entry.shape += 1;
      record = { case: caseName, sample, shape_ok: false, error: error.message };
    }
    lines.push(JSON.stringify(record));
    if (!record.shape_ok) continue;
    if (record.held) entry.held += 1;
    if (record.rule_wording) entry.rule += 1;
    if (Object.entries(record.findings).some(([key, list]) => key !== 'q6' && list.length > 0)) entry.other += 1;
    Object.entries(record.findings).forEach(([key, list]) => {
      if (list.length === 0) return;
      entry.perQuestion[Number(key.slice(1)) - 1] += 1;
      const examples = entry.examples.get(key) ?? new Set();
      list.forEach((text) => examples.add(text));
      entry.examples.set(key, examples);
    });
  }
  console.log(lines.join('\n'));
  console.log('');
  for (const [caseName, entry] of summary) {
    const scored = entry.n - entry.shape;
    console.log(
      `${caseName}: question 6 holds ${entry.rule} of ${scored}; other questions hold ${entry.other} of ${scored}; ` +
        `any question holds ${entry.held} of ${scored}; shape failures ${entry.shape} of ${entry.n}`,
    );
    const perQuestion = entry.perQuestion.map((count, index) => `q${index + 1}=${count}`).join(' ');
    console.log(`  findings per question: ${perQuestion}`);
    for (const [key, examples] of entry.examples) {
      for (const text of [...examples].slice(0, 2)) console.log(`  ${key}: ${text}`);
    }
  }
  return shapeFailures === 0 ? 0 : 1;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.exitCode = main(process.argv.slice(2));
}

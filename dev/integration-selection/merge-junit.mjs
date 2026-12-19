// Merges the nextest JUnit reports of the Rust integration shards into the one report that the land path reads.
//
// Each shard runs a disjoint partition of the same selection, so the merged report keeps every shard's testsuites in
// order under one root. The root counts are the sums of the shards' counts, and its time is the longest shard's time,
// since the shards run side by side. A report whose testcase count differs from its root `tests`, or a testcase that
// two shards both report, is malformed and fails the merge.

import { readFileSync, writeFileSync } from 'node:fs';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

const XML_DECLARATION = /^\s*(?:<\?xml[^>]*\?>\s*)?/;
const ROOT_OPEN = /^<testsuites\b([^>]*?)(\/?)>/;
const ROOT_CLOSE = '</testsuites>';
const ATTRIBUTE = /([\w:.-]+)="([^"]*)"/g;
const TESTCASE_OPEN = /<testcase\b([^>]*?)\/?>/g;
const COUNTED_ROOT_ATTRIBUTES = ['tests', 'failures', 'errors', 'skipped'];

function parseAttributes(text) {
  return Object.fromEntries([...text.matchAll(ATTRIBUTE)].map((match) => [match[1], match[2]]));
}

function parseCount(attributes, name, source) {
  const value = attributes[name];
  if (value === undefined || !/^\d+$/.test(value)) {
    throw new Error(`${source}: the root <testsuites> has no integer ${name} attribute`);
  }
  return Number(value);
}

function parseReport(xml, source) {
  const body = xml.replace(XML_DECLARATION, '');
  const open = ROOT_OPEN.exec(body);
  if (open === null) throw new Error(`${source}: no <testsuites> root element`);
  const attributes = parseAttributes(open[1]);
  const counts = Object.fromEntries(
    COUNTED_ROOT_ATTRIBUTES.map((name) => [name, parseCount(attributes, name, source)]),
  );
  const time = attributes.time;
  if (time === undefined || !/^\d+(\.\d+)?$/.test(time)) {
    throw new Error(`${source}: the root <testsuites> has no numeric time attribute`);
  }

  let inner = '';
  if (open[2] !== '/') {
    const close = body.lastIndexOf(ROOT_CLOSE);
    if (close < open[0].length || body.slice(close + ROOT_CLOSE.length).trim() !== '') {
      throw new Error(`${source}: the <testsuites> root is not closed at the end of the report`);
    }
    inner = body.slice(open[0].length, close);
  }

  const testcases = [...inner.matchAll(TESTCASE_OPEN)].map((match) => parseAttributes(match[1]));
  if (testcases.length !== counts.tests) {
    throw new Error(`${source}: ${testcases.length} testcases, but the root reports tests="${counts.tests}"`);
  }
  return { inner, counts, time: Number(time), testcases };
}

// The merged report's text for the given nextest reports, given as { source, xml } in shard order.
export function mergeJunitReports(reports) {
  if (reports.length === 0) throw new Error('mergeJunitReports needs at least one report');
  const seen = new Set();
  const totals = Object.fromEntries(COUNTED_ROOT_ATTRIBUTES.map((name) => [name, 0]));
  let time = 0;
  const inners = [];
  for (const { source, xml } of reports) {
    const parsed = parseReport(xml, source);
    for (const testcase of parsed.testcases) {
      const identity = `${testcase.classname ?? ''}\u0000${testcase.name ?? ''}`;
      if (seen.has(identity)) {
        throw new Error(`${source}: testcase ${testcase.classname} ${testcase.name} is in two shards`);
      }
      seen.add(identity);
    }
    for (const name of COUNTED_ROOT_ATTRIBUTES) totals[name] += parsed.counts[name];
    time = Math.max(time, parsed.time);
    inners.push(parsed.inner);
  }
  const root = [
    'name="nextest-run"',
    ...COUNTED_ROOT_ATTRIBUTES.map((name) => `${name}="${totals[name]}"`),
    `time="${time}"`,
  ].join(' ');
  return `<?xml version="1.0" encoding="UTF-8"?>\n<testsuites ${root}>${inners.join('')}\n${ROOT_CLOSE}\n`;
}

// The command line: `merge-junit.mjs <output> <report>...`, each report read in the order given.
function main(argv) {
  const [output, ...inputs] = argv;
  if (output === undefined || inputs.length === 0) {
    throw new Error('usage: merge-junit.mjs <output> <report>...');
  }
  const reports = inputs.map((source) => ({ source, xml: readFileSync(source, 'utf8') }));
  writeFileSync(output, mergeJunitReports(reports));
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  try {
    main(process.argv.slice(2));
  } catch (error) {
    console.error(error.message);
    process.exit(1);
  }
}

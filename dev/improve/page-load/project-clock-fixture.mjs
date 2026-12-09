// Projects a clock fixture from one recorded run of the page-load driver: the NetLog capture of the run and the gate
// dumps of the navigations that the fixture keeps. The fixture holds the NetLog URL requests in those navigations'
// windows, which are the requests the clock pairs, and each navigation's own-loader requests, with each request's
// requestWillBeSent event. The projection redacts each session id to a numbered placeholder and each DevTools id to a
// loader or request placeholder, and it moves each localhost port to 8443. It refuses an origin other than localhost
// and the CDN the page loads, and it keeps no header, cookie, body or DNS value: only the NetLog begin, end, URL,
// method and request type, and the DevTools requests and their requestWillBeSent events. The file holds one record per
// line, and each NetLog request's events on one line.
//
//   node dev/improve/page-load/project-clock-fixture.mjs --netlog <capture> --out <fixture> \
//     --dump <gate dump> [--dump <gate dump> ...] [--shift-begin-ms <ms> --shift-navigation <n>]
//
// Each --dump is one navigation's gate dump, in navigation order, and the dumps name consecutive navigations of the
// capture. --shift-begin-ms adds a synthetic shift to the NetLog begin of every request in the window of fixture
// navigation <n>, so each raw delta of that navigation moves by the shift. The run prints each navigation's clock as
// the fixture's own projection computes it.

import fs from 'node:fs';
import path from 'node:path';

import { clockOffsetsOf, clockPairsBeyond } from './devtools-netlog-correlation.mjs';
import { requestsOf } from './netlog-page-load-interval.mjs';

const FIXTURE_ORIGIN = 'https://localhost:8443';
const KEPT_ORIGINS = new Set(['https://cdn.jsdelivr.net']);
const SESSION_ID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi;
const NETLOG_EVENT_TYPES = [
  'REQUEST_ALIVE', 'URL_REQUEST_START_JOB', 'HTTP_TRANSACTION_READ_RESPONSE_HEADERS', 'URL_REQUEST_JOB_BYTES_READ',
  'URL_REQUEST_JOB_FILTERED_BYTES_READ',
];

function optionsOf(argv) {
  const options = { dumps: [] };
  for (let i = 0; i < argv.length; i += 2) {
    const flag = argv[i];
    const value = argv[i + 1];
    if (value === undefined) throw new Error(`${flag} needs a value`);
    if (flag === '--netlog') options.netlog = value;
    else if (flag === '--out') options.out = value;
    else if (flag === '--dump') options.dumps.push(value);
    else if (flag === '--shift-begin-ms') options.shiftMs = Number(value);
    else if (flag === '--shift-navigation') options.shiftNavigation = Number(value);
    else throw new Error(`unknown argument ${flag}`);
  }
  if (options.netlog === undefined || options.out === undefined || options.dumps.length === 0) {
    throw new Error('usage: --netlog <capture> --out <fixture> --dump <gate dump> [--dump ...]');
  }
  if ((options.shiftMs === undefined) !== (options.shiftNavigation === undefined)) {
    throw new Error('--shift-begin-ms and --shift-navigation go together');
  }
  return options;
}

// The redactions of one fixture. Each session id keeps one placeholder for every URL, so two URLs that differ only in
// their id stay different, and the same id is the same placeholder everywhere.
function redactorOf() {
  const sessions = new Map();
  const loaders = new Map();
  const requestIds = new Map();
  const placeholder = (table, prefix, value) => {
    if (!table.has(value)) table.set(value, `${prefix}-${table.size + 1}`);
    return table.get(value);
  };
  return {
    url(href) {
      const parsed = new URL(href);
      if (parsed.protocol === 'https:' && parsed.hostname === 'localhost') {
        parsed.port = '8443';
      } else if (!KEPT_ORIGINS.has(parsed.origin)) {
        throw new Error(`the capture names origin ${parsed.origin}, which the fixture does not keep`);
      }
      return parsed.href.replace(SESSION_ID, (id) => placeholder(sessions, 'session', id.toLowerCase()));
    },
    loader: (value) => placeholder(loaders, 'loader', value),
    request: (value) => placeholder(requestIds, 'request', value),
  };
}

// The NetLog constants that the fixture's events use, copied from the capture's own table, so no number is assumed.
function constantsOf(capture) {
  const pick = (group, names) => Object.fromEntries(names.map((name) => {
    const value = capture.constants?.[group]?.[name];
    if (value === undefined) throw new Error(`the capture's ${group} table has no ${name}`);
    return [name, value];
  }));
  return {
    logEventTypes: pick('logEventTypes', NETLOG_EVENT_TYPES),
    logSourceType: pick('logSourceType', ['URL_REQUEST']),
    logEventPhase: pick('logEventPhase', ['PHASE_BEGIN', 'PHASE_END']),
  };
}

// The kept requests: the requests whose begin lies in the windows of the dumps' navigations and whose URL DevTools
// observed, with the synthetic shift applied to the begins of the shifted navigation's window. A request whose URL no
// DevTools event names cannot pair, so the fixture leaves it out. Returns each request with its navigation's index.
function windowOf(requests, dumps, options) {
  const observed = new Set(dumps.flatMap((dump) => dump.devtools_network_events
    .filter((event) => event.url !== null).map((event) => new URL(event.url).href)));
  const documentHref = dumps[0].href;
  const mainFrames = requests.filter((request) => request.href === documentHref
    && request.requestType === 'main frame');
  const first = dumps[0].navigation;
  dumps.forEach((dump, index) => {
    if (dump.navigation !== first + index) throw new Error('the dumps must name consecutive navigations');
  });
  const begins = mainFrames.slice(first, first + dumps.length).map((request) => request.begin);
  if (begins.length !== dumps.length) throw new Error(`the capture has no navigation ${first + dumps.length - 1}`);
  const end = mainFrames[first + dumps.length]?.begin ?? Infinity;
  const navigationOf = (begin) => begins.findLastIndex((start) => begin >= start);
  return requests.filter((request) => request.begin >= begins[0] && request.begin < end
    && observed.has(request.href)).map((request) => {
    const index = navigationOf(request.begin);
    const shifted = options.shiftMs !== undefined && index === options.shiftNavigation;
    return { request, navigation: index, begin: shifted ? request.begin + options.shiftMs : request.begin };
  });
}

function netlogOf(kept, constants, redact) {
  const source = { type: constants.logSourceType.URL_REQUEST };
  const events = kept.flatMap(({ request, begin }, index) => {
    if (request.method === undefined || request.requestType === undefined) {
      throw new Error(`a request of ${request.href} has no start event in the capture`);
    }
    const id = { ...source, id: index + 1 };
    const time = String(begin);
    return [
      {
        source: id, type: constants.logEventTypes.REQUEST_ALIVE, phase: constants.logEventPhase.PHASE_BEGIN,
        time, params: { url: redact.url(request.href) },
      },
      {
        source: id, type: constants.logEventTypes.URL_REQUEST_START_JOB, phase: constants.logEventPhase.PHASE_BEGIN,
        time, params: { method: request.method, request_type: request.requestType },
      },
      ...(request.end === null ? [] : [{
        source: id, type: constants.logEventTypes.REQUEST_ALIVE, phase: constants.logEventPhase.PHASE_END,
        time: String(request.end), params: {},
      }]),
    ];
  });
  return { constants, events };
}

// One navigation's DevTools trace: its own loader's Network events, and its requests with their start and end times in
// ms. A dump names no method, status or resource type, so the fixture names only the Document, by its request id being
// its loader id and its URL being the document's.
function navigationOf(dump, redact) {
  const sent = dump.devtools_network_events.filter((event) => event.method === 'Network.requestWillBeSent');
  const documents = sent.filter((event) => event.url === dump.href && event.request_id === event.loader_id);
  if (documents.length !== 1) {
    throw new Error(`the dump of navigation ${dump.navigation} has ${documents.length} document requests, not one`);
  }
  const loaderId = documents[0].loader_id;
  const own = dump.devtools_network_events.filter((event) => event.loader_id === loaderId);
  const requests = own.filter((event) => event.method === 'Network.requestWillBeSent').map((event) => {
    const finished = own.find((other) => other.method === 'Network.loadingFinished'
      && other.request_id === event.request_id);
    return {
      requestId: redact.request(event.request_id),
      loaderId: redact.loader(loaderId),
      href: redact.url(event.url),
      type: event === documents[0] ? 'Document' : 'Other',
      startMs: event.timestamp * 1000,
      endMs: finished === undefined ? null : finished.timestamp * 1000,
    };
  });
  const events = own.filter((event) => event.method === 'Network.requestWillBeSent').map((event) => ({
    method: event.method,
    request_id: redact.request(event.request_id),
    loader_id: redact.loader(event.loader_id),
    url: event.url === null ? null : redact.url(event.url),
    timestamp: event.timestamp,
  }));
  return { loaderId: redact.loader(loaderId), requests, events };
}

// The fixture's text: a record per line, and each NetLog request's events (consecutive events of one source) on one
// line. An object without an array or object value is written on one line.
function fixtureTextOf(fixture) {
  const layoutOf = (value, indent) => {
    const inner = `${indent}  `;
    const holdsContainer = (item) => item !== null && typeof item === 'object' && Object.values(item).some(
      (member) => member !== null && typeof member === 'object',
    );
    if (Array.isArray(value)) {
      if (value.length === 0) return '[]';
      const items = value.map((item) => (holdsContainer(item)
        ? `${inner}${layoutOf(item, inner)}`
        : `${inner}${JSON.stringify(item)}`));
      return `[\n${items.join(',\n')}\n${indent}]`;
    }
    if (!holdsContainer(value)) return JSON.stringify(value);
    const members = Object.entries(value).map(([key, member]) => `${inner}${JSON.stringify(key)}: ${
      member !== null && typeof member === 'object' ? layoutOf(member, inner) : JSON.stringify(member)}`);
    return `{\n${members.join(',\n')}\n${indent}}`;
  };
  const sources = [];
  for (const event of fixture.netlog.events) {
    const last = sources.at(-1);
    if (last !== undefined && last[0].source.id === event.source.id) last.push(event);
    else sources.push([event]);
  }
  const netlog = `{\n    "constants": ${layoutOf(fixture.netlog.constants, '    ')},\n    "events": [\n${
    sources.map((group) => `      ${group.map((event) => JSON.stringify(event)).join(', ')}`).join(',\n')}\n    ]\n  }`;
  const members = Object.entries(fixture).map(([key, value]) => `  ${JSON.stringify(key)}: ${
    key === 'netlog' ? netlog : layoutOf(value, '  ')}`);
  return `{\n${members.join(',\n')}\n}\n`;
}

function main(argv) {
  const options = optionsOf(argv);
  const capture = JSON.parse(fs.readFileSync(options.netlog, 'utf8'));
  const dumps = options.dumps.map((file) => JSON.parse(fs.readFileSync(file, 'utf8')));
  if (dumps.some((dump) => dump.href !== dumps[0].href)) throw new Error('the dumps name different documents');
  const redact = redactorOf();
  const constants = constantsOf(capture);
  const kept = windowOf(requestsOf(capture).sort((a, b) => a.begin - b.begin), dumps, options);
  const documentHref = redact.url(dumps[0].href);
  const dumpNames = options.dumps.map((file) => path.basename(file)).join(', ');
  const fixture = {
    source: options.shiftMs === undefined
      ? `projected from ${path.basename(options.netlog)} and ${dumpNames}`
      : `synthetic shift of a real load: projected from ${path.basename(options.netlog)} and ${dumpNames}, with every `
        + `NetLog begin of fixture navigation ${options.shiftNavigation} (its document's included) moved by `
        + `+${options.shiftMs} ms`,
    origin: FIXTURE_ORIGIN,
    documentPath: `${new URL(documentHref).pathname}${new URL(documentHref).search}`,
    shift: options.shiftMs === undefined ? null : { begin_ms: options.shiftMs, navigation: options.shiftNavigation },
    netlog: netlogOf(kept, constants, redact),
    navigations: dumps.map((dump) => navigationOf(dump, redact)),
  };
  fs.writeFileSync(options.out, fixtureTextOf(fixture));
  const clocks = clockOffsetsOf(requestsOf(fixture.netlog), {
    origin: fixture.origin, documentPath: fixture.documentPath, devtoolsNavigations: fixture.navigations,
  });
  for (const clock of clocks) {
    console.log(`CLOCK_FIXTURE navigation=${clock.navigation} median_ms=${clock.ownOffsetMs.toFixed(3)} `
      + `pair_count=${clock.pairCount} document_excess_ms=${clock.documentExcessMs.toFixed(3)} `
      + `excluded_request_count=${clock.excludedRequestCount} pairs_beyond_3ms=${clockPairsBeyond(clock).length}`);
  }
  console.log(`FIXTURE ${options.out} requests=${kept.length} events=${fixture.netlog.events.length}`);
}

main(process.argv.slice(2));

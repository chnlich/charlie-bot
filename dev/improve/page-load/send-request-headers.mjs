// The request header names that a NetLog URL request sent. Its send-headers event lists the request's header lines: an
// HTTP/1.1 request logs HTTP_TRANSACTION_SEND_REQUEST_HEADERS, whose request line is in a separate `line` param, and an
// HTTP/2 request logs HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS, whose list holds the same headers with the pseudo
// headers first. The page load's navigations go over HTTP/2, so both events are read. A header line is "Name: value",
// and a pseudo header line is ":name: value". Names are lowercase, because a header name is matched case-insensitively.

export const SEND_HEADER_EVENT_NAMES = [
  'HTTP_TRANSACTION_SEND_REQUEST_HEADERS', 'HTTP_TRANSACTION_HTTP2_SEND_REQUEST_HEADERS',
];

// The send-headers event types of a netlog, keyed by their value, from the netlog's own constants table. A missing name
// fails the read.
export function sendHeaderTypesOf(netlog) {
  const table = netlog.constants?.logEventTypes;
  return new Set(SEND_HEADER_EVENT_NAMES.map((name) => {
    const value = table?.[name];
    if (value === undefined) throw new Error(`the netlog's logEventTypes table has no ${name}`);
    return value;
  }));
}

// The lowercase name of one header line.
export function headerNameOf(line) {
  const colon = line.indexOf(':', line.startsWith(':') ? 1 : 0);
  return (colon === -1 ? line : line.slice(0, colon)).trim().toLowerCase();
}

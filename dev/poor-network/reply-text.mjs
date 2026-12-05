// The reply text bytes of a long-stream reply: the bytes of the reply's own text in the scripted stream that the bench
// sends (reply-0.ndjson, written by reply.mjs). The long-stream metric divides a reply's socket bytes by this count
// plus the displayed turn-end notice text of the same repetition (turn-end-notice.mjs).
//
// VIEW_OF_TYPE gives the chat view of each charlie-code event type that the scripted stream carries, from the code that
// builds the chat lines:
//   thought              reply text; the event's `text` is the reply's own text (translate.rs, the thought arm).
//   command, observation tool rows. The tool-stream metric counts them, so they are not reply text here.
//   session, result, compact, context
//                        hidden: the session id, the run's final answer, the compaction marker and the context reading
//                        are not shown as chat lines.
// An error or command_progress event is a chat notice that a stream could carry. It is not a turn-end notification
// frame, and this table does not name it: a stream that carries one fails the count.

import fs from 'node:fs';
import path from 'node:path';

// The name of the long-stream definition that this module counts under. A long-stream row carries the name, and the
// report compares two long-stream rows only when their names match. The name says what the row's text count holds: the
// reply's text and the displayed turn-end notice text of the socket frames.
export const TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT = 'turn-end-notice-text-counts-as-content';

const REPLY_STREAM = 'reply-0.ndjson';

// The chat view of each event type. A type that this table does not name fails the count, so a stream never carries
// a type whose view is unknown.
const VIEW_OF_TYPE = new Map([
  ['thought', 'reply'],
  ['command', 'tool'],
  ['observation', 'tool'],
  ['session', 'hidden'],
  ['result', 'hidden'],
  ['compact', 'hidden'],
  ['context', 'hidden'],
]);

// The UTF-8 bytes of the reply text in `dir`'s reply stream, counted under `definition`.
export function replyTextBytes(dir, definition) {
  if (definition !== TURN_END_NOTICE_TEXT_COUNTS_AS_CONTENT) {
    throw new Error(`unknown long-stream definition ${JSON.stringify(definition)}`);
  }
  let bytes = 0;
  for (const line of fs.readFileSync(path.join(dir, REPLY_STREAM), 'utf8').split('\n')) {
    if (line.length === 0) {
      continue;
    }
    const event = JSON.parse(line);
    const view = viewOf(event);
    switch (view) {
      case 'reply':
        bytes += Buffer.byteLength(textField(event, 'text'));
        break;
      case 'tool':
      case 'hidden':
        break;
      default:
        throw new Error(`no count for chat view ${JSON.stringify(view)}`);
    }
  }
  return bytes;
}

function viewOf(event) {
  const view = VIEW_OF_TYPE.get(event.type);
  if (view === undefined) {
    throw new Error(`reply stream event type ${JSON.stringify(event.type)} has no chat view in reply-text.mjs`);
  }
  return view;
}

// A field that the translator requires. An absent field fails the count, as the translator's error does.
function fieldOf(event, key) {
  if (!Object.hasOwn(event, key)) {
    throw new Error(`reply stream ${event.type} event lacks ${key}`);
  }
  return event[key];
}

function textField(event, key) {
  const value = fieldOf(event, key);
  if (typeof value !== 'string') {
    throw new Error(`reply stream ${event.type} event ${key} is not a string`);
  }
  return value;
}

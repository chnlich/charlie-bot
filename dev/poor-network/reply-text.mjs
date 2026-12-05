// The reply text bytes of a long-stream reply: the bytes the browser renders to the reader in the chat view. The
// long-stream metric divides a reply's socket bytes by this count, so the count sets how far the metric is held to its
// target. A notice the reader sees counts as reply content. Text the reader never sees does not count.
//
// The count reads the scripted stream that the bench sends (reply-0.ndjson, written by reply.mjs). VIEW_OF_TYPE gives
// the chat view of each charlie-code event type, from the code that builds the chat lines:
//   thought              reply text; the event's `text` is the reply's own text (translate.rs, the thought arm).
//   error                a notice: "Error: " and the message, or "Error: Unknown error" when the message is empty
//                        (translate.rs; event_builders.rs make_error_event; aggregator.rs, ChatEventType::Error).
//   command_progress     a notice: the progress line that translate.rs builds from the event's fields and from the
//                        command that the stream named under the same id.
//   command, observation tool rows. The tool-stream metric counts them, so they are not reply text here.
//   session, result, compact, context
//                        hidden: the session id, the run's final answer, the compaction marker and the context reading
//                        are not shown as chat lines.

import fs from 'node:fs';
import path from 'node:path';

// The name of the long-stream definition that this module counts under. A long-stream row carries the name, and the
// report compares two long-stream rows only when their names match.
export const NOTICE_COUNTS_AS_CONTENT = 'notice-counts-as-content';

const REPLY_STREAM = 'reply-0.ndjson';

// The chat view of each event type. A type that this table does not name fails the count, so a stream never carries
// a type whose view is unknown.
const VIEW_OF_TYPE = new Map([
  ['thought', 'reply'],
  ['error', 'notice'],
  ['command_progress', 'notice'],
  ['command', 'tool'],
  ['observation', 'tool'],
  ['session', 'hidden'],
  ['result', 'hidden'],
  ['compact', 'hidden'],
  ['context', 'hidden'],
]);

// The most characters of a command that a progress line quotes (translate.rs, COMMAND_NOTE_CHARS).
const COMMAND_NOTE_CHARS = 80;

// The characters that str_methods::is_whitespace accepts, which the translator's command note splits on: the Unicode
// White_Space set and the separators U+001C to U+001F.
const WHITESPACE_RUN = /[\p{White_Space}\x1c-\x1f]+/u;

// The UTF-8 bytes of the reply text in `dir`'s reply stream, counted under `definition`.
export function replyTextBytes(dir, definition) {
  if (definition !== NOTICE_COUNTS_AS_CONTENT) {
    throw new Error(`unknown long-stream definition ${JSON.stringify(definition)}`);
  }
  const commands = new Map();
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
      case 'notice':
        bytes += Buffer.byteLength(noticeText(event, commands));
        break;
      case 'tool':
        if (event.type === 'command') {
          commands.set(textField(event, 'id'), textField(event, 'command'));
        }
        break;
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

// The text that the chat view shows for a notice event.
function noticeText(event, commands) {
  switch (event.type) {
    case 'error': {
      // The translator passes an absent message as an empty one, and the chat view shows an empty message as unknown.
      const message = Object.hasOwn(event, 'message') ? textField(event, 'message') : '';
      return `Error: ${message === '' ? 'Unknown error' : message}`;
    }
    case 'command_progress':
      return progressLine(event, commands);
    default:
      throw new Error(`no notice text for event type ${JSON.stringify(event.type)}`);
  }
}

// The progress line of a command_progress event: its state, its elapsed time, its pid and, when the stream named the
// command under the same id, that command's note.
function progressLine(event, commands) {
  const id = textField(event, 'id');
  const elapsed = numberField(event, 'elapsed_seconds');
  const state = fieldOf(event, 'killed') ? 'terminated' : 'still running';
  const duration = elapsed >= 60 ? `${formatG(elapsed / 60)} min` : `${formatG(elapsed)} s`;
  const command = commands.get(id);
  const suffix = command === undefined ? '' : `: ${commandNote(command)}`;
  return `Command ${state} after ${duration} (pid ${fieldOf(event, 'pid')})${suffix}`;
}

// The command with each whitespace run collapsed to one space, cut to its first characters.
function commandNote(command) {
  const words = command.split(WHITESPACE_RUN).filter((word) => word.length > 0);
  return Array.from(words.join(' ')).slice(0, COMMAND_NOTE_CHARS).join('');
}

// The number that C's %g prints with six significant digits, as text_repr::format_g writes it, for a finite number.
function formatG(number) {
  const [mantissa, exponentText] = number.toExponential(5).split('e');
  const exponent = Number(exponentText);
  if (exponent >= -4 && exponent < 6) {
    return trimFractionZeros(number.toFixed(5 - exponent));
  }
  const sign = exponent < 0 ? '-' : '+';
  return `${trimFractionZeros(mantissa)}e${sign}${String(Math.abs(exponent)).padStart(2, '0')}`;
}

function trimFractionZeros(text) {
  return text.includes('.') ? text.replace(/0+$/, '').replace(/\.$/, '') : text;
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

function numberField(event, key) {
  const value = fieldOf(event, key);
  if (typeof value !== 'number') {
    throw new Error(`reply stream ${event.type} event ${key} is not a number`);
  }
  return value;
}

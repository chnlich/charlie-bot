// The talk page's screen text. The screen is English in every language setting. The words the model reads, the spoken
// sentences the chief receives and the words the page matches against speech come from the server's table
// (`window.TALK_TABLE`, set from `voice.languages`), not from this file.
const TALK_SCREEN = {
  state: {
    idle: 'Not listening',
    starting: 'Starting',
    listening: 'Listening',
    saying: 'Talking',
    reading: 'Reading a reply from {name}',
    waiting: 'Waiting for your yes',
    sending: 'Sending to the chief',
    sent: 'Sent to the chief',
    refused: 'Approve this on the screen after you park',
    offline: 'Offline: {reason}',
    paused: 'Paused: the page was hidden',
  },
  button: {start: 'Start talking', end: 'End talk', retry: 'Try again'},
  start: {
    title: 'Talk to the chief',
    parked: 'Use it only while parked until you have done the parked test.',
    parkedConfirm: 'I tested this page while parked and it works.',
    chief: 'Chief session',
    chiefNone: 'Choose the chief session',
    chiefNeeded: 'Choose the chief session before you start.',
    parkedNeeded: 'Confirm the parked test before you start.',
  },
  notice: {
    tokenFailed: 'Could not open the voice session: {reason}. Retrying.',
    connectionDropped: 'The voice connection dropped. {unsent}The page keeps listening and connects again when you speak or a reply arrives.',
    micFailed: 'The microphone is not available: {reason}',
    refused: 'That message has an approval word, so it was not sent. Approve it on the screen after you park.',
    notSent: 'The message was not sent to the chief. Say it again to send it.',
    accepted: 'Sent to the chief.',
    sendRetry: 'No network. The message will be sent when the connection returns.',
    resumed: 'Talk had stopped while the page was hidden. {unsent}Listening again.',
    skipped: 'Skipped. That session stays unread.',
    sessionFailed: 'Could not read {name}: {reason}. Retrying.',
    listFailed: 'Could not list the sessions: {reason}. Retrying.',
    sendFailed: 'The chief did not take the message: {reason}.',
  },
  log: {you: 'You', page: 'Talk', chief: 'Sent to the chief', reply: 'Reply from {name}'},
  reason: {offline: 'no network', unknown: 'unknown error'},
};

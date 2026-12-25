// The quiet inside the person's speech, as the trial talk sends it. The voice service can drop every word after a
// one-syllable opener (a spoken "OK") when the pause after it is about 300 ms; with the quiet cut to 200 ms it kept
// them (dev/talk-score/README.md). A longer pause loses its middle: TALK_TRIAL_KEPT_PAUSE_MS stays after the last word
// and the same before the next one, where soft syllables sound as low as the room. The quiet before the first word
// and after the last one goes out whole.
const TALK_TRIAL_KEPT_PAUSE_MS = 100;
// The stretch of samples judged quiet or not: 20 ms.
const TALK_TRIAL_PAUSE_WINDOW = TALK_MIC_RATE / 50;
// Only a window below this level (-46 dBFS) is quiet, however loud the room. A level that follows the room, as the
// speech detector's does, rises in a car until soft syllables count as quiet, and cutting those lost words. In a room
// this loud nothing is cut.
const TALK_TRIAL_PAUSE_QUIET_RMS = 0.005;

function createTalkTrialPause() {
  const keep = TALK_TRIAL_KEPT_PAUSE_MS / 1000 * TALK_MIC_RATE;
  let spoken = false;
  // The samples of quiet sent since the last loud window.
  let quiet = 0;
  // The quiet blocks not sent yet. Their middle is dropped if speech goes on, and all are sent if the speech ends here.
  let held = [];

  // The held blocks and `block`, whose speech starts at `first`, without the middle of a long pause.
  function cutMiddle(block, first) {
    const from = Math.max(0, keep - quiet);
    const to = held.reduce((total, part) => total + part.length, 0) + first - keep;
    if (to <= from) return [...held, block];
    let at = 0;
    return [...held, block].flatMap((part) => {
      const start = at;
      at += part.length;
      if (at <= from || start >= to) return [part];
      return [part.subarray(0, Math.max(0, from - start)), part.subarray(to - start)].filter((piece) => piece.length);
    });
  }

  return {
    // The blocks to send now for `block`.
    take(block) {
      let first = -1;
      let last = -1;
      for (let at = 0; at < block.length; at += TALK_TRIAL_PAUSE_WINDOW) {
        if (talkRms(block.subarray(at, at + TALK_TRIAL_PAUSE_WINDOW)) < TALK_TRIAL_PAUSE_QUIET_RMS) continue;
        if (first < 0) first = at;
        last = Math.min(block.length, at + TALK_TRIAL_PAUSE_WINDOW);
      }
      if (first < 0) {
        if (!spoken) return [block];
        if (held.length || quiet + block.length > keep) {
          held.push(block);
          return [];
        }
        quiet += block.length;
        return [block];
      }
      const out = spoken ? cutMiddle(block, first) : [block];
      spoken = true;
      quiet = block.length - last;
      held = [];
      return out;
    },
    // The speech ended: answers the blocks still held and starts over.
    end() {
      const rest = held;
      spoken = false;
      quiet = 0;
      held = [];
      return rest;
    },
  };
}

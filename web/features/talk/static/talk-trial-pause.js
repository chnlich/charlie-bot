// The quiet inside the person's speech, as the trial talk sends it: at most TALK_TRIAL_SENT_PAUSE_MS of it. The voice
// service can drop every word after a one-syllable opener (a spoken "OK") when the pause after it is about 300 ms; with
// the quiet cut to 200 ms it kept them (dev/talk-score/README.md). Blocks go out as recorded, except the one in which
// speech goes on after a longer pause, which loses the head of its quiet. The quiet before the first word and after the
// last one goes out whole.
const TALK_TRIAL_SENT_PAUSE_MS = 200;
// The stretch of samples judged quiet or not: 20 ms.
const TALK_TRIAL_PAUSE_WINDOW = TALK_MIC_RATE / 50;
// Below this level (-46 dBFS) a window is quiet in any room. A browser's noise suppression can take the room to nearly
// zero, where the detector's level calls a word's dying sound or a faint tick speech and the pause is never cut.
const TALK_TRIAL_PAUSE_MIN_RMS = 0.005;

function createTalkTrialPause() {
  const cap = TALK_TRIAL_SENT_PAUSE_MS / 1000 * TALK_MIC_RATE;
  let spoken = false;
  // The samples of quiet sent since the last loud window.
  let quiet = 0;
  // The quiet blocks past the cap. They are dropped if speech goes on and sent if the speech ends here.
  let held = [];

  return {
    // The blocks to send now for `block`. A window below the level `quietBelow` is quiet.
    take(block, quietBelow) {
      const level = Math.max(quietBelow, TALK_TRIAL_PAUSE_MIN_RMS);
      let first = -1;
      let last = -1;
      for (let at = 0; at < block.length; at += TALK_TRIAL_PAUSE_WINDOW) {
        if (talkRms(block.subarray(at, at + TALK_TRIAL_PAUSE_WINDOW)) < level) continue;
        if (first < 0) first = at;
        last = Math.min(block.length, at + TALK_TRIAL_PAUSE_WINDOW);
      }
      if (first < 0) {
        if (!spoken) return [block];
        if (held.length || quiet + block.length > cap) {
          held.push(block);
          return [];
        }
        quiet += block.length;
        return [block];
      }
      const pause = quiet + held.reduce((total, part) => total + part.length, 0) + first;
      // A long pause keeps the quiet just before the speech, up to the cap with what already went.
      const out = spoken && pause > cap ? [block.subarray(Math.max(0, first - Math.max(0, cap - quiet)))]
        : [...held, block];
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

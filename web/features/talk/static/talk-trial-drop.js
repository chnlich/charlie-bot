// Which turns of the front the talk drops, and the gate that decides it before the turn's first sound. The voice
// model cannot stay silent: told to, it says so aloud. So its rules (prompts/talk_front.md) have it say 「略过」 for
// words that are not for it and 「闭麦」 when he tells it to stop, and the page drops that turn: no sound, no line,
// nothing posted. It also speaks stage directions now and then, and those turns are dropped the same way.
//
// Forms the rule was made for: 「略过。」, 「略过 ---」, 「（略过）」, 「«略过»」, 「略过 --- The user is speaking to
// someone else」, 「*(静音)*」, 「（没有说话）」, 「（保持安静）」, 「……（保持安静，等他把话说完）」, a transcript of
// zero-width characters only, and a transcript that comes with no audio.

// What may stand before a turn's first word: spaces, punctuation, symbols and zero-width characters.
const TALK_TRIAL_DROP_LEAD = /^[\s\p{P}\p{S}\p{Cf}]*/u;
// A bracket or an asterisk in that lead opens a stage direction.
const TALK_TRIAL_STAGE_OPENER = /[（(【[［｛{〔*＊]/;
const TALK_TRIAL_STOP_WORDS = ['闭麦', '閉麥'];
const TALK_TRIAL_SKIP_WORDS = ['略过', '略過', ...TALK_TRIAL_STOP_WORDS];
// Audio with no transcript yet is held this long. The page looks at most 100 ms apart, so it plays within 300 ms.
const TALK_TRIAL_WORDS_WAIT_MS = 200;

// The verdict on a turn's transcript as far as it has arrived: 'drop', 'play', or null while more text may change it.
function talkTrialVerdict(words) {
  const lead = words.match(TALK_TRIAL_DROP_LEAD)[0];
  const rest = words.slice(lead.length);
  if (TALK_TRIAL_STAGE_OPENER.test(lead) || TALK_TRIAL_SKIP_WORDS.some((skip) => rest.startsWith(skip))) return 'drop';
  return TALK_TRIAL_SKIP_WORDS.some((skip) => skip.startsWith(rest)) ? null : 'play';
}

// The verdict on a turn that is over. Audio whose transcript never decided anything is an answer and plays; a
// transcript with no audio was never said, and one of zero-width characters says nothing.
function talkTrialEndVerdict(words, hasAudio) {
  if (talkTrialVerdict(words) === 'drop') return 'drop';
  if (!hasAudio) return words ? 'drop' : 'play';
  return words && !words.replace(/[\s\p{Cf}]/gu, '') ? 'drop' : 'play';
}

// Whether a dropped turn says that he told the front to stop.
function talkTrialStops(words) {
  const rest = words.slice(words.match(TALK_TRIAL_DROP_LEAD)[0].length);
  return TALK_TRIAL_STOP_WORDS.some((stop) => rest.startsWith(stop));
}

// One gate serves a talk, a turn of the front at a time. `audio(data)` and `words(text)` take the turn's frames and
// `end()` closes it. `play(data)` and `show(text)` get what passes, and `stop()` silences audio that passed before the
// transcript said to drop it.
function createTalkTrialGate({now, play, show, stop}) {
  let turn;

  function reset() {
    turn = {words: '', shown: 0, held: [], heldSince: null, hasAudio: false, open: false, dropped: false};
  }
  reset();

  // Lets the held audio through, and the words not yet shown if they are known to be an answer.
  function pass(wordsToo) {
    turn.open = true;
    for (const data of turn.held) play(data);
    turn.held = [];
    if (!wordsToo || turn.shown === turn.words.length) return;
    show(turn.words.slice(turn.shown));
    turn.shown = turn.words.length;
  }

  function drop() {
    if (turn.open) stop();
    turn.dropped = true;
    turn.held = [];
  }

  function judge() {
    if (turn.dropped) return;
    const verdict = talkTrialVerdict(turn.words);
    if (verdict === 'drop') drop();
    else if (verdict === 'play' && turn.hasAudio) pass(true);
  }

  return {
    audio(data) {
      // A dropped turn's audio counts too: the turn must stay dropped while more of it arrives.
      turn.hasAudio = true;
      if (turn.dropped) return;
      turn.heldSince ??= now();
      if (turn.open) return play(data);
      turn.held.push(data);
      judge();
    },
    words(text) {
      turn.words += text;
      judge();
    },
    // Releases audio whose transcript is late. Words that may still become a drop keep it until they are decided
    // or the turn ends.
    tick() {
      if (!turn.open && !turn.dropped && !turn.words && turn.hasAudio
        && now() - turn.heldSince >= TALK_TRIAL_WORDS_WAIT_MS) pass(false);
    },
    // The turn answers words that were not for the front (talk-trial-judge.js): it ends as a skipped one.
    skip: drop,
    // Forgets the held audio: the person spoke over it. The turn's verdict stays.
    mute() {
      turn.held = [];
    },
    // The open turn's transcript as far as it has arrived.
    said: () => turn.words,
    // An empty end can belong to the telling that the person interrupted.
    hasContent: () => turn.hasAudio || Boolean(turn.words),
    // Closes the turn and answers false for one that passed, 'stop' for a stop and 'skip' for any other dropped one.
    end() {
      if (!turn.dropped) {
        if (talkTrialEndVerdict(turn.words, turn.hasAudio) === 'drop') drop();
        else if (turn.hasAudio) pass(true);
      }
      const dropped = turn.dropped && (talkTrialStops(turn.words) ? 'stop' : 'skip');
      reset();
      return dropped;
    },
    // The turn is gone unheard.
    reset,
  };
}

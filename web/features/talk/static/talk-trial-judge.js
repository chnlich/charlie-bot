// Whom an utterance is for, after another voice spoke: the speaker gate keeps a passenger from the front, and the
// driver's reply to the passenger still reaches it. The server asks a text model (talk/judge.rs), and the controller
// holds the front's answer for the verdict. Every doubt answers the driver.

// An utterance that starts this long after a dropped one ended, or sooner, is judged.
const TALK_TRIAL_JUDGE_COVER_MS = 20000;
// The longest the answer waits for a verdict once it could sound.
const TALK_TRIAL_JUDGE_BOUND_MS = 1000;
// The lines of the talk so far that the judge reads.
const TALK_TRIAL_JUDGE_LINES = 12;

// `deps`: fetchFn, now(). `decided()` is called when a verdict arrives.
function createTalkTrialJudge(deps, talkName, decided) {
  // Whether the server has a judge.
  let on = false;
  // When the newest dropped utterances ended.
  let drops = [];
  const lines = [];
  let count = 0;
  // The newest utterance: `words` are all of it, `fresh` those since the person last began to speak, `asked` the call
  // whose verdict counts, and `audioAt` when the front's answer to it first sounded.
  let turn = null;

  // The seconds from the passenger's words to the utterance, or null when it is not judged.
  function since(of) {
    if (!on || !of) return null;
    const ms = of.startedAt - Math.max(...drops.filter((end) => end <= of.startedAt));
    return ms <= TALK_TRIAL_JUDGE_COVER_MS ? Math.round(ms / 100) / 10 : null;
  }

  const pending = () => Boolean(turn) && !turn.ruled && since(turn) !== null;

  function ask() {
    const of = turn;
    if (!pending() || !of.words.trim()) return;
    const call = {};
    of.asked = call;
    of.verdict = null;
    const body = {talk: talkName, utterance: of.id, since: since(of), words: of.words, history: lines};
    talkRequestJson(deps.fetchFn, '/api/voice/talk/trial/judge',
      {method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify(body)})
      .then((data) => data.verdict, (error) => {
        console.warn('talk: no verdict', error);
        return 'talk';
      })
      .then((verdict) => {
        // The person has gone on since, or the answer no longer waits.
        if (of !== turn || of.asked !== call || of.ruled) return;
        of.verdict = verdict;
        decided();
      });
  }

  return {
    enable(judged) {
      on = Boolean(judged);
    },
    dropped(endedAt) {
      drops = [...drops, endedAt].slice(-4);
    },
    // The person begins to speak. `goesOn` says the front still owes an answer to what they said before. Answers the
    // utterance as it stood, for `restore`.
    start(goesOn, startedAt) {
      const before = turn;
      // Words after another voice are a new utterance, though the page still holds what came before that voice.
      turn = goesOn && before && !before.ruled && !drops.some((end) => end > before.startedAt)
        ? {...before, ended: false, fresh: '', verdict: null, asked: null}
        : {id: ++count, startedAt, words: '', fresh: '', ended: false, ruled: false, verdict: null, asked: null,
          audioAt: null};
      return before;
    },
    // The relay dropped what they began: it was not them.
    restore(before) {
      turn = before;
    },
    end() {
      if (!turn) return;
      turn.ended = true;
      if (turn.fresh.trim()) ask();
    },
    // Words of the utterance. Words after its end replace the question already asked.
    heard(text) {
      if (!turn || turn.ruled) return;
      turn.words += text;
      turn.fresh += text;
      if (turn.ended && text.trim()) ask();
    },
    audio() {
      if (turn) turn.audioAt ??= deps.now();
    },
    // The held answer was thrown away.
    discardAudio() {
      if (turn) turn.audioAt = null;
    },
    // For a held answer whose quiet ended at `releaseAt`: 'wait', 'play' or 'skip'.
    ruling(releaseAt) {
      if (!pending()) return 'play';
      if (!turn.asked) ask();
      const late = turn.audioAt !== null
        && deps.now() >= Math.max(releaseAt, turn.audioAt) + TALK_TRIAL_JUDGE_BOUND_MS;
      if (!turn.verdict && !late) return 'wait';
      if (!turn.verdict) console.warn(`talk: no verdict in time${turn.words.trim() ? '' : ', no words'}`);
      turn.ruled = true;
      return turn.verdict === 'other' ? 'skip' : 'play';
    },
    pending,
    // Whether the newest utterance was judged to be for someone else.
    aside: () => Boolean(turn?.ruled) && turn.verdict === 'other',
    // The held answer is gone with its socket or its talk.
    close() {
      if (turn) turn.ruled = true;
    },
    // One finished line of the talk: 'driver' or 'talk'.
    line(speaker, text) {
      const words = text.replace(/\s+/g, ' ').trim();
      if (!words) return;
      const last = lines.at(-1);
      if (speaker === 'talk' && last && !last.talk) last.talk = words;
      else lines.push({driver: speaker === 'driver' ? words : '', talk: speaker === 'talk' ? words : ''});
      if (lines.length > TALK_TRIAL_JUDGE_LINES) lines.shift();
    },
  };
}

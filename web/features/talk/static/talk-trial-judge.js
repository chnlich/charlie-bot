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
  // The answer the page holds or waits for. `parts` are the sounds it answers, oldest first: {id, startedAt, endedAt,
  // words}. A verdict belongs to the question asked, and the wait is counted from the held answer's first audio, so a
  // sound that adds no words changes neither.
  let parts = [];
  let asked = null;
  let audioAt = null;
  let deadline = null;
  let ruled = false;
  let skipped = false;

  // The seconds from the passenger's words to `startedAt`, or null when speech from then on is not judged.
  function since(startedAt) {
    if (!on) return null;
    const ms = startedAt - Math.max(...drops.filter((end) => end <= startedAt));
    return ms <= TALK_TRIAL_JUDGE_COVER_MS ? Math.round(ms / 100) / 10 : null;
  }

  // The utterance to judge: the newest sound with words, and those before it with no other voice between them. Null
  // while no words have arrived.
  function question() {
    const last = parts.findLastIndex((part) => part.words.trim());
    if (last < 0) return null;
    let first = last;
    while (first > 0 && !drops.some((end) => end > parts[first - 1].startedAt && end <= parts[first].startedAt)) first--;
    const words = parts.slice(first, last + 1).map((part) => part.words).join('');
    return {id: parts[first].id, startedAt: parts[first].startedAt, words};
  }

  // The verdict on the utterance as it stands, or null.
  function verdict() {
    const of = question();
    return of && asked?.id === of.id && asked.words === of.words ? asked.verdict : null;
  }

  function pending() {
    if (ruled || !parts.length) return false;
    return since((question() ?? parts.at(-1)).startedAt) !== null;
  }

  function ask() {
    const of = question();
    // Nothing is asked while the person is still speaking.
    if (!pending() || !of || parts.at(-1).endedAt === null) return;
    if (asked?.id === of.id && asked.words === of.words) return;
    const call = {id: of.id, words: of.words, verdict: null};
    asked = call;
    const body = {talk: talkName, utterance: of.id, since: since(of.startedAt), words: of.words, history: lines};
    talkRequestJson(deps.fetchFn, '/api/voice/talk/trial/judge',
      {method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify(body)})
      .then((data) => data.verdict, (error) => {
        console.warn('talk: no verdict', error);
        return 'talk';
      })
      .then((answer) => {
        // The words have changed since, or the answer no longer waits.
        if (asked !== call || ruled) return;
        call.verdict = answer;
        decided();
      });
  }

  function discardAudio() {
    audioAt = null;
    deadline = null;
  }

  return {
    enable(judged) {
      on = Boolean(judged);
    },
    // The relay dropped the sound that ended at `endedAt`: another voice. Words that arrived during it were of the
    // sound before.
    dropped(endedAt) {
      drops = [...drops, endedAt].slice(-4);
      const at = parts.findIndex((part) => part.endedAt === endedAt);
      if (at < 0) return;
      const [gone] = parts.splice(at, 1);
      if (at > 0) parts[at - 1].words += gone.words;
    },
    // The person begins to speak. `goesOn` says the front still owes an answer to what they said before.
    start(goesOn, startedAt) {
      if (!goesOn || ruled) {
        parts = [];
        asked = null;
        ruled = false;
        skipped = false;
        discardAudio();
      }
      parts.push({id: ++count, startedAt, endedAt: null, words: ''});
    },
    end(endedAt) {
      const part = parts.at(-1);
      if (!part) return;
      part.endedAt = endedAt;
      ask();
    },
    // The service transcribes a sound after its end: words that arrive during one are of the sound before.
    heard(text) {
      const part = parts.findLast((sound) => sound.endedAt !== null) ?? parts.at(-1);
      if (!part || ruled) return;
      part.words += text;
      if (text.trim()) ask();
    },
    audio() {
      audioAt ??= deps.now();
    },
    // The held answer was thrown away.
    discardAudio,
    // For a held answer whose quiet ended at `releaseAt`: 'wait', 'play' or 'skip'. `arrived` says the answer has
    // brought audio or words; until then there is nothing to skip, and a skip would miss it.
    ruling(releaseAt, arrived) {
      if (!pending()) return skipped ? 'skip' : 'play';
      ask();
      // Set once: a later sound moves `releaseAt`, and must not start the wait again.
      if (audioAt !== null) deadline ??= Math.max(releaseAt, audioAt) + TALK_TRIAL_JUDGE_BOUND_MS;
      const found = verdict();
      const late = deadline !== null && deps.now() >= deadline;
      if (found ? found === 'other' && !arrived : !late) return 'wait';
      if (!found) console.warn(`talk: no verdict in time${question() ? '' : ', no words'}`);
      ruled = true;
      skipped = found === 'other';
      return skipped ? 'skip' : 'play';
    },
    pending,
    // Whether the utterance was judged to be for someone else.
    aside: () => skipped || verdict() === 'other',
    // The held answer is gone with its socket or its talk, or it brought nothing in time.
    close() {
      skipped ||= verdict() === 'other';
      ruled = true;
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

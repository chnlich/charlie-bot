// When the front's telling of a result counts as stopped in the middle. The case it was made for: the front's words
// stopped after a comma inside the third of three items, nothing more came, nobody spoke, and the rest was never told.
// The front words a result in its own way and may shorten it, so the handed text proves nothing: its own words do.
// A telling is stopped when they end inside a sentence, or when nothing of it arrived at all. One that stops right
// after a sentence's end passes for complete. A stopped telling gets the rest told once (talk-trial-client.js).

// A sentence's end, with the quotes and brackets that may close after it. A finished answer's transcript ends so.
const TALK_TRIAL_SENTENCE_END = /[。！？.!?\u2026]["'”’」』）)\]】]*$/;
// A telling whose words end inside a sentence is over once nothing has arrived or played for this long.
const TALK_TRIAL_STALL_MS = 5000;

const talkTrialMidSentence = (words) => words.trim() !== '' && !TALK_TRIAL_SENTENCE_END.test(words.trim());

// `said` is the telling's words and `from` when its audio started, or null when none came.
const talkTrialStopped = ({said, from}) => talkTrialMidSentence(said) || (from === null && !said.trim());

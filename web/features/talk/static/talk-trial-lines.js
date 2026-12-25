// The person's lines for the back when the server transcribes each utterance itself (the open answer's `transcribes`):
// the back reads only text, and the live model's own transcript drops words. The server sends one transcript for each
// utterance ended on the socket, in order. The line takes it, or the live model's transcript of that utterance when it
// is empty or will not come.

// `add(text)` gives one finished line to the outbox.
function createTalkLines(add) {
  // The ended utterances whose transcript is not in yet, oldest first: each the live model's text of it so far.
  let waiting = [];

  const line = (text) => { if (text.trim()) add(text); };

  return {
    ended: () => waiting.push({heard: ''}),
    // The live model transcribes an utterance after its end, so its words belong to the newest ended one.
    heard: (text) => { if (waiting.length) waiting[waiting.length - 1].heard += text; },
    transcript(text) {
      const utterance = waiting.shift();
      if (utterance) line(text || utterance.heard);
    },
    // The socket is gone, so no transcript of its utterances will come.
    drop() {
      for (const utterance of waiting) line(utterance.heard);
      waiting = [];
    },
    pending: () => waiting.length > 0,
  };
}

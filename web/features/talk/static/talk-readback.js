// The speech of one waiting message: the server's speech of the page's own text, played through the page's playback.
// The words come from the text the page holds, so no model can change them. Audio is held while the person speaks and
// starts once they are quiet. `onAudible` runs when the first sound plays, which is from when a yes can answer the
// message. `onFail` runs when the speech fails or ends without a sound; a speech that `stop` ended reports nothing.
function talkReadback({fetchFn, playback, text, speaking, onAudible, onFail}) {
  let stopped = false;
  let audible = false;
  let reader = null;
  let held = [];

  function flush() {
    if (stopped || (!audible && speaking())) return;
    for (const block of held.splice(0)) {
      playback.play(block);
      if (!audible && !talkIsSilent(block)) {
        audible = true;
        onAudible();
      }
    }
  }

  function cancel() {
    // The stream is dropped whether or not the browser takes the cancel: nothing reads it any more.
    if (reader) reader.cancel().catch((error) => console.warn('talk: the speech stream did not cancel', error));
  }

  async function run() {
    const response = await talkSpeak(fetchFn, text);
    reader = response.body.getReader();
    if (stopped) return cancel();
    // A network block can end inside a 16-bit sample; its first byte waits for the next block.
    let odd = new Uint8Array(0);
    for (;;) {
      const {done, value} = await reader.read();
      if (stopped) return;
      if (done) break;
      const bytes = new Uint8Array(odd.length + value.length);
      bytes.set(odd);
      bytes.set(value, odd.length);
      const even = bytes.length - (bytes.length % 2);
      odd = bytes.slice(even);
      if (!even) continue;
      held.push(talkBase64FromBytes(bytes.subarray(0, even)));
      flush();
    }
    if (!audible && held.every(talkIsSilent)) throw new Error('the speech held no sound');
  }

  run().catch((error) => {
    if (!stopped) onFail(error);
  });

  return {
    flush,
    stop() {
      if (stopped) return;
      stopped = true;
      held = [];
      cancel();
      if (audible) playback.stop();
    },
  };
}

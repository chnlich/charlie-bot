// The trial talk's microphone capture. An AudioWorklet reads the microphone on the audio thread, so a busy page loses
// no audio: the blocks wait and arrive late, each with the time it was recorded. A browser that refuses the worklet
// gets talk-audio.js's capture on the page's main thread.

// The samples of one block: 21 ms at 48 kHz. The end of the person's speech is judged block by block, so a short block
// marks it early.
const TALK_CAPTURE_BLOCK = 1024;
// Blocks sent and not yet taken by the page, at most: about 13 s at 48 kHz. Beyond it new blocks are dropped, so a
// frozen page cannot gather them without limit.
const TALK_CAPTURE_MAX_UNTAKEN = 600;
// The mapping from the audio clock to the page's clock is taken again when it is off by more than this: the clocks
// drift, and the audio clock stands still while the context is suspended.
const TALK_CAPTURE_CLOCK_SLIP_MS = 100;

const TALK_CAPTURE_WORKLET_SOURCE = `
class TalkCaptureProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.block = new Float32Array(${TALK_CAPTURE_BLOCK});
    this.filled = 0;
    this.untaken = 0;
    this.stopped = false;
    this.port.onmessage = (event) => {
      if (event.data === 'taken') this.untaken -= 1;
      else this.stopped = true;
    };
  }

  process(inputs) {
    // With no input the block takes zeros, so the audio's length stays the time that passed.
    const channel = inputs[0]?.[0];
    const length = channel ? channel.length : 128;
    for (let i = 0; i < length; i++) {
      this.block[this.filled++] = channel ? channel[i] : 0;
      if (this.filled < this.block.length) continue;
      this.filled = 0;
      if (this.untaken >= ${TALK_CAPTURE_MAX_UNTAKEN}) continue;
      this.untaken += 1;
      this.port.postMessage({samples: this.block.slice(), endFrame: currentFrame + i + 1});
    }
    return !this.stopped;
  }
}
registerProcessor('talk-capture', TalkCaptureProcessor);
`;

// talkMic's `prepare`: loads the worklet into `context` before the microphone opens, so no audio of an open microphone
// waits for the module. Answers the attach function: attach(context, source, onChunk) starts the capture and answers its
// detach. `onChunk(samples, rate, recordedAt)` gets `recordedAt`, the block's end on the performance.now() clock.
async function talkTrialCapture(context) {
  try {
    const url = URL.createObjectURL(new Blob([TALK_CAPTURE_WORKLET_SOURCE], {type: 'application/javascript'}));
    try {
      await context.audioWorklet.addModule(url);
    } finally {
      URL.revokeObjectURL(url);
    }
  } catch (error) {
    console.warn('talk: the capture worklet was refused', error);
    return talkScriptCapture;
  }
  return talkWorkletCapture;
}

function talkWorkletCapture(context, source, onChunk) {
  const node = new AudioWorkletNode(context, 'talk-capture', {numberOfInputs: 1, numberOfOutputs: 0});
  // performance.now() at the audio clock's zero.
  let zero = null;
  node.port.onmessage = ({data}) => {
    node.port.postMessage('taken');
    // currentTime is read live, so a block that waited for the page does not shift the mapping.
    const now = performance.now() - context.currentTime * 1000;
    if (zero === null || Math.abs(now - zero) > TALK_CAPTURE_CLOCK_SLIP_MS) zero = now;
    onChunk(data.samples, context.sampleRate, zero + data.endFrame / context.sampleRate * 1000);
  };
  source.connect(node);
  return () => {
    node.port.onmessage = null;
    node.port.postMessage('stop');
    node.disconnect();
  };
}

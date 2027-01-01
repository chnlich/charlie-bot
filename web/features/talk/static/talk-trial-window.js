// The floating window that keeps a talk alive behind another app on Android, and the watch over the talk's microphone.
//
// A plain page behind another app loses its microphone after seconds and is frozen after minutes. With a video
// picture-in-picture window open, Android treats the page as visible. The window's picture is a canvas with the talk's
// state in a few words; a hidden page gets no animation frames, so it is drawn when the state changes.

// A person who brings the page back through the window closes it a moment before the page counts as shown. The close is
// judged after this wait.
const TALK_WINDOW_CLOSE_SETTLE_MS = 1000;
// A hidden page whose microphone gives only zeros for this long has lost it.
const TALK_MIC_DEAF_SECONDS = 3;

// The words and colours of each state, from the Talk page's palette.
const TALK_WINDOW_VIEWS = {
  connecting: {words: ['Connecting'], back: '#0f172a', ink: '#93c5fd'},
  listening: {words: ['Listening'], back: '#0f172a', ink: '#f8fafc'},
  talking: {words: ['Talking'], back: '#1d4a9e', ink: '#ffffff'},
  lost: {words: ['Connection', 'lost'], back: '#0f172a', ink: '#fbbf24'},
  deaf: {words: ['Microphone', 'lost'], back: '#0f172a', ink: '#fbbf24'},
};

// `onClosedHidden()` runs when the person closes the window while the page is hidden.
function createTalkTrialWindow(onClosedHidden) {
  // Elsewhere than Android there is no window, and the page behaves as one without it.
  if (!/Android/.test(navigator.userAgent) || !document.pictureInPictureEnabled) {
    return {open: () => null, close() {}, isOpen: () => false, show() {}};
  }
  const canvas = document.createElement('canvas');
  canvas.width = 320;
  canvas.height = 180;
  const ink = canvas.getContext('2d');
  const video = document.createElement('video');
  video.muted = true;
  video.playsInline = true;
  let drawn = null;
  // Counts closes: a window that opens after its talk ended is closed at once.
  let closes = 0;
  let open = false;
  // Whether this talk has been listening, which makes a later connect a lost connection.
  let connected = false;

  function draw(name) {
    if (name === drawn) return;
    drawn = name;
    const view = TALK_WINDOW_VIEWS[name];
    ink.fillStyle = view.back;
    ink.fillRect(0, 0, canvas.width, canvas.height);
    ink.fillStyle = view.ink;
    ink.font = '700 48px system-ui, sans-serif';
    ink.textAlign = 'center';
    ink.textBaseline = 'middle';
    view.words.forEach((word, i) => {
      ink.fillText(word, canvas.width / 2, canvas.height / 2 + (i - (view.words.length - 1) / 2) * 56);
    });
  }

  function play() {
    video.play().catch((error) => console.warn('talk: the window video did not start', error));
  }

  // The video is made ready when the page loads, so the tap's request does not wait.
  video.srcObject = canvas.captureStream();
  draw('connecting');
  play();
  video.addEventListener('leavepictureinpicture', () => {
    // close() clears `open` first, so only the person's close gets past this.
    if (!open) return;
    open = false;
    const at = closes;
    setTimeout(() => {
      if (at === closes && document.visibilityState === 'hidden') onClosedHidden();
    }, TALK_WINDOW_CLOSE_SETTLE_MS);
  });

  async function request(at) {
    if (video.readyState < HTMLMediaElement.HAVE_METADATA) {
      await new Promise((resolve) => video.addEventListener('loadedmetadata', resolve, {once: true}));
    }
    await video.requestPictureInPicture();
    open = true;
    if (at !== closes) close();
  }

  function close() {
    closes += 1;
    connected = false;
    if (!open) return;
    open = false;
    document.exitPictureInPicture().catch((error) => console.warn('talk: the window did not close', error));
  }

  return {
    // Call it first in the tap's handler: the browser grants the window only to a fresh tap. Answers a promise that
    // settles once the window is open or refused, or null when there is nothing to wait for. A refusal leaves the talk
    // without a window.
    open() {
      if (open) return null;
      drawn = null;
      draw('connecting');
      // A closed window leaves its video paused.
      play();
      return request(closes).catch((error) => console.warn('talk: the floating window was refused', error));
    },
    close,
    isOpen: () => open,
    // `key` is the page's state key.
    show({key, talking, deaf}) {
      if (key === 'listening') connected = true;
      if (deaf) draw('deaf');
      else if (key !== 'listening') draw(connected ? 'lost' : 'connecting');
      else draw(talking ? 'talking' : 'listening');
    },
  };
}

// Notes from an output of their own, which plays when the talk's output is gone. Two falling: the microphone is lost and
// the page still tries to get it back; two rising: it is back. Three falling: the talk ended without his End tap.
const TALK_MIC_LOST_NOTES = [880, 587];
const TALK_MIC_BACK_NOTES = [587, 880];
const TALK_ENDED_NOTES = [880, 698, 587];

function talkNotes(pitches) {
  const context = new AudioContext();
  context.resume().catch((error) => console.warn('talk: the notes did not play', error));
  pitches.forEach((pitch, i) => {
    const tone = context.createOscillator();
    const gain = context.createGain();
    gain.gain.value = 0.3;
    tone.frequency.value = pitch;
    tone.connect(gain).connect(context.destination);
    const at = context.currentTime + i * 0.2;
    tone.start(at);
    tone.stop(at + 0.16);
    if (i === pitches.length - 1) tone.onended = () => context.close();
  });
}

// The talk's microphone, opened again when it is lost. `openMic(onEnded)` answers a talkMic that calls `onEnded` when
// its track ends. `lost()` runs once when the microphone gives the page nothing while it is hidden, `back()` when it gives
// sound again, and `failed(error)` when it cannot be opened again with the page in front.
function talkTrialMicWatch(openMic, {lost, back, failed}) {
  let running = false;
  let onChunk = null;
  let deaf = false;
  let zeros = 0;

  const mic = openMic(() => {
    if (running) reopen();
  });

  function deafen() {
    if (deaf) return;
    deaf = true;
    lost();
  }

  function take(samples, rate, recordedAt) {
    if (samples.some((value) => value !== 0)) {
      zeros = 0;
      if (deaf) {
        deaf = false;
        back();
      }
    } else if (document.visibilityState === 'hidden') {
      zeros += samples.length;
      // The stream stays open: Android gives the sound back to it when the reason for the silence ends.
      if (zeros >= rate * TALK_MIC_DEAF_SECONDS) deafen();
    } else {
      zeros = 0;
    }
    onChunk(samples, rate, recordedAt);
  }

  async function reopen() {
    mic.stop();
    zeros = 0;
    try {
      await mic.start(take);
    } catch (error) {
      if (!running) return;
      if (document.visibilityState !== 'hidden') return failed(error);
      console.warn('talk: the microphone did not open again', error);
      deafen();
    }
  }

  return {
    start(chunkTaker) {
      running = true;
      onChunk = chunkTaker;
      return mic.start(take);
    },
    stop() {
      running = false;
      deaf = false;
      mic.stop();
    },
    // The page is shown again, where a lost microphone can open.
    shown() {
      if (running && deaf) reopen();
    },
    deaf: () => deaf,
  };
}

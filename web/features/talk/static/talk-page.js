// The talk page: binds the controller to the screen, the microphone, the speaker, the browser's storage and the page's
// visibility. The start screen holds the chief picker, the parked-car notice and the start button. A page opened by a
// tap on the home card (`?from=home`) or on the sidebar's Talk link (`?from=sidebar`) with the microphone already
// allowed and the parked test confirmed starts by itself.
const TALK_CHIEF_KEY = 'charliebot-talk-chief';
const TALK_PARKED_KEY = 'charliebot-talk-parked-confirmed';
// The `from` values that mark a tap: the page starts by itself when one of them opened it.
const TALK_TAP_SOURCES = ['home', 'sidebar'];
// The browser storage name of the access key, as config.js names it. The talk page does not load config.js.
const TALK_ACCESS_KEY_NAME = 'charliebot_access_key';
// The page's timer checks the poll and the reading start at this interval, so
// a due poll or a queued reply waits at most this long for the next check.
const TALK_TICK_MS = 250;

(function talkPage() {
  const text = TALK_SCREEN;
  const $ = (id) => document.getElementById(id);
  const screen = {
    state: $('talk-state'),
    log: $('talk-log'),
    notice: $('talk-notice'),
    retry: $('talk-retry'),
    toggle: $('talk-toggle'),
    start: $('talk-start'),
    chief: $('talk-chief'),
    parked: $('talk-parked'),
    main: $('talk-main'),
  };
  const reportError = (error) => console.error(error);

  let controller = null;
  let timer = null;
  let audio = null;
  let wakeSentinel = null;

  function fillStartScreen() {
    $('talk-title').textContent = text.start.title;
    $('talk-parked-note').textContent = text.start.parked;
    $('talk-parked-label').textContent = text.start.parkedConfirm;
    $('talk-chief-label').textContent = text.start.chief;
    screen.parked.checked = localStorage.getItem(TALK_PARKED_KEY) === '1';
    screen.toggle.textContent = text.button.start;
    screen.retry.textContent = text.button.retry;
  }

  // The session list for the chief picker: every open session, the same list the reader walks.
  async function loadChiefChoices() {
    const stored = localStorage.getItem(TALK_CHIEF_KEY);
    const rows = await talkOpenSessions(fetch);
    screen.chief.replaceChildren();
    const none = new Option(text.start.chiefNone, '');
    screen.chief.append(none);
    for (const row of rows) {
      screen.chief.append(new Option(row.name, row.id, false, row.id === stored));
    }
  }

  function showNotice(line) {
    screen.notice.textContent = line;
    screen.notice.hidden = false;
  }

  function hideNotice() {
    screen.notice.textContent = '';
    screen.notice.hidden = true;
  }

  // A notice describes the state that raised it. It stays until the page talks again or recovers from offline, so a
  // refusal does not stay on the screen through the next reply.
  function showState(line, key) {
    const previous = screen.state.dataset.key;
    screen.state.textContent = line;
    screen.state.dataset.key = key;
    screen.retry.hidden = key !== 'offline';
    if (key === 'reading' || key === 'saying' || (key === 'listening' && previous === 'offline')) {
      screen.notice.hidden = true;
    }
  }

  function addLine(label, line) {
    const item = document.createElement('li');
    const who = document.createElement('span');
    who.className = 'who';
    who.textContent = label;
    const body = document.createElement('span');
    body.textContent = line;
    item.append(who, body);
    screen.log.append(item);
    item.scrollIntoView({block: 'end'});
  }

  // The model's words and the page's fixed sounds: a rising pair for an accepted send, a short tone before a reply,
  // and a low tone for a notice. The sounds play on the page's own audio context, apart from the model's audio.
  function cue(kind) {
    const context = audio.context;
    const notes = {read: [660], accepted: [880, 1320], notice: [330]}[kind];
    if (!notes) throw new Error(`unknown sound ${kind}`);
    notes.forEach((frequency, index) => {
      const oscillator = context.createOscillator();
      const gain = context.createGain();
      oscillator.frequency.value = frequency;
      gain.gain.value = 0.15;
      oscillator.connect(gain).connect(context.destination);
      const at = context.currentTime + index * 0.18;
      oscillator.start(at);
      oscillator.stop(at + 0.15);
    });
  }

  function wakeLock() {
    return {
      acquire() {
        wakeSentinel = navigator.wakeLock.request('screen');
        wakeSentinel.catch((error) => {
          reportError(error);
          showNotice(error.message);
        });
      },
      release() {
        if (wakeSentinel) wakeSentinel.then((sentinel) => sentinel.release()).catch(reportError);
        wakeSentinel = null;
      },
    };
  }

  function makeController() {
    const context = new AudioContext({sampleRate: TALK_OUT_RATE});
    audio = {context};
    return createTalkController({
      table: window.TALK_TABLE,
      fetchFn: (path, init) => fetch(path, init),
      openSocket: (url) => new WebSocket(url),
      relayUrl: (path) => talkRelayUrl(location.origin, path, localStorage.getItem(TALK_ACCESS_KEY_NAME)),
      mic: talkMic(navigator.mediaDevices, () => new AudioContext()),
      playback: talkPlayback(context),
      cue,
      ui: {showState, addLine, showNotice, hideNotice},
      wakeLock: wakeLock(),
      now: () => performance.now(),
      // The wall clock, which the server's message timestamps are read against.
      wallNow: () => Date.now(),
      sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
      random: Math.random,
      report: reportError,
    });
  }

  // Starts the talk with the chosen chief. A missing chief or an unconfirmed parked test is shown on the screen and
  // stops the start.
  async function start() {
    const chief = screen.chief.value;
    if (!chief) return showNotice(text.start.chiefNeeded);
    if (!screen.parked.checked) return showNotice(text.start.parkedNeeded);
    localStorage.setItem(TALK_CHIEF_KEY, chief);
    localStorage.setItem(TALK_PARKED_KEY, '1');
    controller = makeController();
    screen.start.hidden = true;
    screen.main.hidden = false;
    screen.toggle.textContent = text.button.end;
    timer = setInterval(() => controller.tick(), TALK_TICK_MS);
    await controller.start(chief);
  }

  function stopTimer() {
    if (timer !== null) clearInterval(timer);
    timer = null;
  }

  function end() {
    stopTimer();
    controller.stop();
    controller = null;
    screen.main.hidden = true;
    screen.start.hidden = false;
    screen.toggle.textContent = text.button.start;
  }

  screen.toggle.addEventListener('click', () => {
    if (controller) end();
    else start().catch((error) => {
      reportError(error);
      showNotice(error.message);
    });
  });
  screen.retry.addEventListener('click', () => {
    if (controller) controller.retry().catch(reportError);
  });
  document.addEventListener('visibilitychange', () => {
    if (!controller) return;
    if (document.visibilityState === 'hidden') controller.pause();
    else controller.resume().catch(reportError);
  });

  fillStartScreen();
  // The chief picker is filled before a start, so an automatic start finds the chief the browser stored.
  const choicesLoaded = loadChiefChoices().catch((error) => {
    reportError(error);
    showNotice(talkFormat(text.notice.listFailed, {reason: error.message}));
  });
  const tapSource = new URLSearchParams(location.search).get('from');
  if (TALK_TAP_SOURCES.includes(tapSource) && localStorage.getItem(TALK_PARKED_KEY) === '1') {
    choicesLoaded
      .then(() => navigator.permissions.query({name: 'microphone'}))
      .then((status) => (status.state === 'granted' ? start() : null))
      .catch((error) => {
        reportError(error);
        showNotice(error.message);
      });
  }
})();

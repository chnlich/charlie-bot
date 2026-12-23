// The trial talk's screen, in the #talk-trial part of the Talk tab. It takes the tab over while the shown session is
// the trial session (window.TALK_TRIAL_SESSION), except for the entries that keep today's talk. talk-page.js calls
// `window.talkTrial` for that.

(function talkTrialPage() {
  const section = document.getElementById('talk-trial');
  if (!section) return;
  const SESSION = window.TALK_TRIAL_SESSION;
  const $ = (id) => document.getElementById(id);
  const stage = section.previousElementSibling;
  const screen = {
    state: $('talk-trial-state'),
    hint: $('talk-trial-hint'),
    log: $('talk-trial-log'),
    notice: $('talk-trial-notice'),
    button: $('talk-trial-toggle'),
    parked: $('talk-trial-parked'),
  };
  let client = null;
  let timer = null;
  let sentinel = null;
  // Set while the talk was stopped because the page was hidden, so it starts again when the page shows.
  let resume = false;
  // Entries that keep today's talk; while one of them holds the tab the trial stays off it.
  let declined = false;

  const report = (error) => console.error(error);

  function show() {
    const wanted = !declined && SESSION_ID === SESSION;
    section.hidden = !wanted;
    stage.hidden = wanted;
    if (!wanted && client) end();
    // Today's talk runs on across a session switch, and the trial's screen would hide it.
    if (wanted && !$('tab-talk').classList.contains('hidden')) window.talkEndToday();
  }

  function showState(key, line) {
    section.dataset.key = key;
    screen.state.textContent = line;
    if (key === 'listening') screen.notice.hidden = true;
  }

  function line(speaker, text, id) {
    let item = screen.log.querySelector(`[data-line="${id}"]`);
    if (!item) {
      screen.log.querySelector('.newest')?.classList.remove('newest');
      item = document.createElement('li');
      item.dataset.line = id;
      item.className = speaker === 'You' ? 'by-you newest' : 'by-talk newest';
      const bubble = document.createElement('div');
      bubble.className = 'bubble';
      const who = document.createElement('span');
      who.className = 'who';
      who.textContent = speaker;
      bubble.append(who, document.createElement('p'));
      item.append(bubble);
      screen.log.append(item);
      while (screen.log.children.length > 30) screen.log.firstElementChild.remove();
    }
    item.querySelector('p').textContent = text.trim();
    section.classList.add('has-lines');
    item.scrollIntoView({block: 'end'});
  }

  function notice(text) {
    screen.notice.textContent = text;
    screen.notice.hidden = false;
  }

  function setRunning(running) {
    section.classList.toggle('running', running);
    screen.button.textContent = running ? 'End talk' : 'Start talking';
    screen.parked.hidden = !running;
  }

  function release() {
    if (timer !== null) clearInterval(timer);
    timer = null;
    if (sentinel) sentinel.then((lock) => lock.release()).catch(report);
    sentinel = null;
    client = null;
  }

  function end() {
    client.stop();
    release();
    setRunning(false);
    showState('idle', 'Not listening');
  }

  async function start() {
    if (client) return;
    screen.notice.hidden = true;
    const context = window.talkAudioContext || (window.talkAudioContext = new AudioContext({sampleRate: TALK_OUT_RATE}));
    Promise.resolve(context.resume()).catch(report);
    client = createTalkTrialClient({
      fetchFn: (path, init) => fetch(path, init),
      openSocket: (url) => new WebSocket(url),
      relayUrl: (path) => talkRelayUrl(location.origin, path, localStorage.getItem(ACCESS_KEY_NAME)),
      mic: talkMic(navigator.mediaDevices, () => new AudioContext()),
      playback: talkPlayback(context),
      storage: localStorage,
      now: () => performance.now(),
      sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
      random: Math.random,
      report,
      ui: {showState, line, notice},
      ended: (reason) => {
        release();
        setRunning(false);
        showState('idle', 'Not listening');
        notice(reason);
      },
    }, SESSION);
    setRunning(true);
    if (navigator.wakeLock) {
      sentinel = navigator.wakeLock.request('screen');
      sentinel.catch(report);
    }
    const started = client;
    try {
      await started.start();
    } catch (error) {
      report(error);
      if (client === started) end();
      notice(`The microphone is not available: ${error.message}`);
      return;
    }
    if (client === started) timer = setInterval(() => started.tick().catch(report), 100);
  }

  screen.button.addEventListener('click', () => {
    if (client) end();
    else start().catch(report);
  });
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'hidden' && client) {
      resume = true;
      end();
    } else if (document.visibilityState === 'visible' && resume) {
      resume = false;
      if (!section.hidden) start().catch(report);
    }
  });
  document.addEventListener('charliebot:active-session-changed', show);
  document.addEventListener('charliebot:session-switched', show);
  setRunning(false);
  showState('idle', 'Not listening');
  loadPageStyles('talk-trial', ['/static/features/talk/talk-trial.css']).catch(report);

  window.talkTrial = {
    // Takes the entry when the shown session is the trial session and the entry is not one that keeps today's talk.
    enter(source) {
      declined = source === 'sidebar' || source === 'home';
      show();
      return !declined && SESSION_ID === SESSION;
    },
    show,
    // The tab was left: the microphone does not run while the Talk surface is invisible.
    hide() {
      if (client) end();
    },
  };
  show();
})();

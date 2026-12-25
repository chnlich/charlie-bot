// The Talk tab where `voice.talk.trial` is configured (window.TALK_TRIAL_SESSION): every entry opens the trial session
// and this screen, and the header tab's tap starts the talk at once, without waiting for the session to load.

(function talkTrialPage() {
  const section = document.getElementById('talk-trial');
  // The welcome view carries no tab panels; the entries there are inert.
  if (!section) return;
  const SESSION = window.TALK_TRIAL_SESSION;
  const $ = (id) => document.getElementById(id);
  const panel = $('tab-talk');
  const screen = {
    state: $('talk-trial-state'),
    hint: $('talk-trial-hint'),
    log: $('talk-trial-log'),
    notice: $('talk-trial-notice'),
    button: $('talk-trial-toggle'),
    parked: $('talk-trial-parked'),
  };
  // Whether the Talk tab is the shown one.
  let visible = false;
  // The open of the trial session while it runs: repeated entries share it.
  let opening = null;
  let client = null;
  let timer = null;
  let sentinel = null;
  // Set while the talk was stopped because the page was hidden, so it starts again when the page shows.
  let resume = false;

  const report = (error) => console.error(error);

  function showState(key, line) {
    section.dataset.key = key;
    screen.state.textContent = line;
    if (key === 'listening') screen.notice.hidden = true;
  }

  function line(speaker, text, id) {
    window.talkTrialFollow.keep(() => {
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
    });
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
    window.talkTrialSide.show(null);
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
      mic: talkMic(navigator.mediaDevices, () => new AudioContext(), talkTrialCapture),
      playback: talkPlayback(context),
      storage: localStorage,
      now: () => performance.now(),
      sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
      random: Math.random,
      report,
      ui: {showState, line, notice, looked: (data) => window.talkTrialSide.show(data)},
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

  // Opens the trial session with the page's own open. With no session open, switchSession would load a new page and
  // lose the tap, so that case takes openSession, which lands in place.
  function openTrialSession() {
    if (SESSION_ID === SESSION || opening) return;
    let open;
    if (SESSION_ID === null) {
      const url = new URL(location.href);
      url.searchParams.set('session', SESSION);
      history.replaceState(history.state, '', url.href);
      open = openSession(SESSION, null, true);
    } else {
      open = switchSession(SESSION);
    }
    opening = Promise.resolve(open).catch(report).finally(() => { opening = null; });
  }

  // openTalkTab calls this after the switch to the tab lands. Only the header tab's tap starts the talk by itself.
  globalThis.talkEnter = function (source) {
    openTrialSession();
    if (source === 'tab') start().catch(report);
  };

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
      if (visible) start().catch(report);
    }
  });
  // The Talk tab belongs to the trial session: a pick of another session shows its chat, and the welcome view removes
  // the tab's panel. Both end the talk.
  document.addEventListener('charliebot:active-session-changed', () => {
    if (SESSION_ID === null) {
      visible = false;
      if (client) end();
    } else if (visible && SESSION_ID !== SESSION) {
      switchTab('chat');
    }
  });
  // A session switch rewrites the address without the mode flag.
  document.addEventListener('charliebot:session-switched', () => {
    if (visible) talkWriteParam(true);
  });
  setRunning(false);
  showState('idle', 'Not listening');
  loadPageStyles('talk-trial', ['/static/features/talk/talk-trial.css']).catch(report);

  registerTab({
    id: 'talk',
    showsChat: false,
    fullScreenOnMobile: false,
    keepOnSessionSwitch: true,
    onShow() {
      visible = true;
      panel.classList.remove('hidden');
      talkWriteParam(true);
    },
    // The microphone does not run while the Talk surface is invisible.
    onHide() {
      visible = false;
      panel.classList.add('hidden');
      talkWriteParam(false);
      if (client) end();
    },
  });
})();

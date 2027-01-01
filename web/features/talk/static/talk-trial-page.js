// The Talk tab's screen. Every entry opens the trial session (`voice.talk.trial.session`, window.TALK_TRIAL_SESSION)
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
  let mic = null;
  // The floating window that keeps the talk going behind another app (talk-trial-window.js). Closing it there ends the
  // talk, which starts again when the page shows.
  const floating = createTalkTrialWindow(() => {
    if (!client) return;
    resume = true;
    endUnasked();
  });
  // Set while Android's microphone opens ahead of the talk: a second tap then starts nothing.
  let opensMic = false;
  let pendingMic = null;
  let playback = null;
  let timer = null;
  let sentinel = null;
  // Set while the talk was stopped because the page was hidden, so it starts again when the page shows.
  let resume = false;

  const report = (error) => console.error(error);

  function showState(key, line) {
    section.dataset.key = key;
    screen.state.textContent = line;
    if (key === 'listening') screen.notice.hidden = true;
    paintWindow();
  }

  function paintWindow() {
    floating.show({key: section.dataset.key, talking: Boolean(playback?.busy()), deaf: Boolean(mic?.deaf())});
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

  function releasePendingMic() {
    if (pendingMic) pendingMic();
    pendingMic = null;
  }

  function release() {
    releasePendingMic();
    if (timer !== null) clearInterval(timer);
    timer = null;
    if (sentinel) sentinel.then((lock) => lock.release()).catch(report);
    sentinel = null;
    client = null;
    mic = null;
    playback = null;
    floating.close();
    // An output left open would keep the volume keys on the call volume after the talk.
    if (talkMicOpensFirst() && window.talkAudioContext) {
      window.talkAudioContext.close().catch(report);
      window.talkAudioContext = null;
    }
    window.talkTrialSide.show(null);
  }

  function end() {
    client.stop();
    release();
    setRunning(false);
    showState('idle', 'Not listening');
  }

  // The talk ends and he did not tap End, nor leave its screen by a tap of his own: he may not be looking.
  function endUnasked() {
    end();
    talkNotes(TALK_ENDED_NOTES);
  }

  function micUnavailable(error) {
    report(error);
    notice(`The microphone is not available: ${error.message}`);
  }

  async function start() {
    if (client || opensMic) return;
    // First: the browser grants the window only to a fresh tap, and the first tap's video is not ready yet, so the
    // steps that follow wait until the request is made.
    const windowing = floating.open();
    if (windowing) {
      opensMic = true;
      await windowing;
      opensMic = false;
      if (!visible) return floating.close();
    }
    screen.notice.hidden = true;
    let releaseFirstMic = null;
    if (talkMicOpensFirst()) {
      opensMic = true;
      try {
        releaseFirstMic = await talkOpenMicFirst(navigator.mediaDevices);
      } catch (error) {
        floating.close();
        return micUnavailable(error);
      } finally {
        opensMic = false;
      }
      // The person left the Talk tab or the page while the microphone opened.
      if (!visible || (document.visibilityState === 'hidden' && !floating.isOpen())) {
        floating.close();
        return releaseFirstMic();
      }
    }
    pendingMic = releaseFirstMic;
    try {
      await startClient();
    } finally {
      // A later start may already own a different microphone.
      if (pendingMic === releaseFirstMic) releasePendingMic();
    }
  }

  async function startClient() {
    const context = window.talkAudioContext || (window.talkAudioContext = new AudioContext({sampleRate: TALK_OUT_RATE}));
    Promise.resolve(context.resume()).catch(report);
    mic = talkTrialMicWatch(
      (onEnded) => talkMic(navigator.mediaDevices, () => new AudioContext(), talkTrialCapture, onEnded), {
        lost: () => {
          talkNotes(TALK_MIC_LOST_NOTES);
          paintWindow();
        },
        back: () => {
          talkNotes(TALK_MIC_BACK_NOTES);
          paintWindow();
        },
        failed: (error) => {
          endUnasked();
          micUnavailable(error);
        },
      });
    playback = talkPlayback(context);
    client = createTalkTrialClient({
      fetchFn: (path, init) => fetch(path, init),
      openSocket: (url) => new WebSocket(url),
      relayUrl: (path) => talkRelayUrl(location.origin, path, localStorage.getItem(ACCESS_KEY_NAME)),
      mic,
      playback,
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
        talkNotes(TALK_ENDED_NOTES);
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
      if (client === started) end();
      return micUnavailable(error);
    }
    if (client === started) {
      timer = setInterval(() => {
        started.tick().catch(report);
        paintWindow();
      }, 100);
    }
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
    if (document.visibilityState === 'visible') mic?.shown();
    if (document.visibilityState === 'hidden' && client && !floating.isOpen()) {
      resume = true;
      endUnasked();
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

// The talk tab's adapter: binds the controller to the #tab-talk panel of the session page, the microphone, the
// speaker, the browser's storage and the page's visibility. The tab keeps the standalone page's safety contract —
// the exact yes, the send once — through the same modules; this file owns only the screen, the entries and the
// mode state. The send target is the server's configured default session (window.TALK_SESSION), fixed for the
// page's run: an entry opens that session first, and browsing other sessions never moves it.
// The session the talk opens and sends to: the server's configured default.
const TALK_SESSION = window.TALK_SESSION;
// The URL parameter that marks the talk mode while the tab is the visible one.
const TALK_TALK_PARAM = 'talk';
// The entry gestures that may start the talk by themselves: the header tab, the sidebar link and the home card.
const TALK_ENTRY_SOURCES = ['home', 'sidebar', 'tab'];
// The page's timer checks the poll and the reading start at this interval, so
// a due poll or a queued reply waits at most this long for the next check.
const TALK_TICK_MS = 250;
// The Start screen's setup cards and the driving view's pending rule. The adapter owns this copy, so the copy table
// the control modules read (talk-text.js) stays as it is.
const TALK_CARD_COPY = {
  micTitle: 'Microphone access',
  micText: 'The browser asks for microphone access in this page when the talk starts.',
  micAllowed: 'Allowed',
  micBlocked: 'Blocked',
  micAsked: 'Asked on start',
  chiefText: 'The server\'s default session.',
  chiefDefault: 'Default session',
  pendingRule: 'Say yes to send. Anything else keeps it unsent.',
};

(function talkPage() {
  const panel = document.getElementById('tab-talk');
  // The welcome view carries no tab panels; the entries there are inert.
  if (!panel) return;
  const text = TALK_SCREEN;
  const $ = (id) => document.getElementById(id);
  const screen = {
    state: $('talk-state'),
    log: $('talk-log'),
    notice: $('talk-notice'),
    retry: $('talk-retry'),
    toggle: $('talk-toggle'),
    start: $('talk-start'),
    main: $('talk-main'),
    pending: $('talk-pending'),
    pendingText: $('talk-pending-text'),
    pendingWho: $('talk-pending-who'),
    micStatus: $('talk-mic-status'),
    chiefName: $('talk-chief-name'),
    chiefText: $('talk-chief-text'),
    chiefStatus: $('talk-chief-status'),
    parkedNote: $('talk-parked-note'),
  };
  const reportError = (error) => console.error(error);

  // A setup card's status pill: ok is the plain pill, warn and bad recolor it for a state that wants attention.
  function setStatusPill(el, label, tone) {
    el.textContent = label;
    el.classList.toggle('talk-card-status-warn', tone === 'warn');
    el.classList.toggle('talk-card-status-bad', tone === 'bad');
  }

  let controller = null;
  let timer = null;
  let audio = null;
  let wakeSentinel = null;
  // Whether the talk tab is the shown one; the mode flag and the resume rule read it.
  let talkVisible = false;
  // The switch that opens the configured session, while it runs: repeated entries share it, so no second switch starts.
  let chiefOpen = null;
  // Set when the configured session's open failed and no later open has landed it: Start then sends nothing.
  let chiefOpenFailed = false;

  // The configured session's name as the page shows it, while the page displays that session; '' otherwise, so the
  // row falls back to the id.
  function chiefSessionName() {
    if (typeof composerTargetSession !== 'function') return '';
    const shown = composerTargetSession();
    return shown.id === TALK_SESSION && typeof shown.name === 'string' ? shown.name : '';
  }

  // The start screen's cards name the configured session and the microphone. The send target is the configured
  // session whatever is open.
  function refreshStartRows() {
    const name = chiefSessionName() || TALK_SESSION;
    screen.chiefName.textContent = name;
    screen.chiefText.textContent = TALK_CARD_COPY.chiefText;
    setStatusPill(screen.chiefStatus, TALK_CARD_COPY.chiefDefault, 'ok');
  }

  // The microphone card reports what the browser's permission API says, read-only: the query never prompts. Where the
  // API cannot answer, the card says the permission is asked when the talk starts, which is what getUserMedia does.
  function refreshMicStatus() {
    const apply = (state) => {
      if (state === 'granted') setStatusPill(screen.micStatus, TALK_CARD_COPY.micAllowed, 'ok');
      else if (state === 'denied') setStatusPill(screen.micStatus, TALK_CARD_COPY.micBlocked, 'bad');
      else setStatusPill(screen.micStatus, TALK_CARD_COPY.micAsked, 'warn');
    };
    if (typeof navigator === 'undefined' || typeof navigator.permissions?.query !== 'function') {
      apply('unknown');
      return;
    }
    navigator.permissions.query({name: 'microphone'})
      .then((permission) => {
        permission.onchange = () => {
          navigator.permissions.query({name: 'microphone'})
            .then((next) => apply(next.state))
            .catch(() => apply('unknown'));
        };
        apply(permission.state);
      })
      .catch((error) => {
        console.warn('talk: the microphone permission probe failed', error);
        apply('unknown');
      });
  }

  function fillStartScreen() {
    $('talk-title').textContent = text.start.title;
    $('talk-parked-note').textContent = text.note.parked;
    $('talk-mic-title').textContent = TALK_CARD_COPY.micTitle;
    $('talk-mic-text').textContent = TALK_CARD_COPY.micText;
    $('talk-chief-label').textContent = text.start.chief;
    $('talk-pending-rule').textContent = TALK_CARD_COPY.pendingRule;
    screen.pendingWho.textContent = text.log.you;
    screen.toggle.textContent = text.button.start;
    screen.retry.textContent = text.button.retry;
    refreshStartRows();
    refreshMicStatus();
  }

  function showNotice(line) {
    screen.notice.textContent = line;
    screen.notice.hidden = false;
  }

  function hideNotice() {
    screen.notice.textContent = '';
    screen.notice.hidden = true;
  }

  // The pending card is the visual focus of a waiting state: the exact words that a yes sends, large enough to check
  // at a glance. It shows only while the controller holds a proposal.
  function syncPending(key) {
    const proposal = controller && controller.state().proposal;
    const waiting = key === 'waiting' && proposal;
    screen.pending.hidden = !waiting;
    if (waiting) screen.pendingText.textContent = proposal.text;
  }

  // A notice describes the state that raised it. It stays until the page talks again or gets its connection back, so a
  // refusal does not stay on the screen through the next reply.
  function showState(line, key) {
    const previous = screen.state.dataset.key;
    screen.state.textContent = line;
    screen.state.dataset.key = key;
    screen.retry.hidden = key !== 'offline';
    syncPending(key);
    if (key === 'reading' || key === 'waiting' || (key === 'listening' && (previous === 'offline' || previous === 'connecting'))) {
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
    return (next) => {
      body.textContent = next;
      item.scrollIntoView({block: 'end'});
    };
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

  // A context resume can answer a promise or nothing on older webkit, and can throw; a context that will not start
  // costs only the sound, so the failure stays a warning and never stops the talk.
  function resumeAudio(context) {
    try {
      Promise.resolve(context.resume())
        .catch((error) => console.warn('talk: the audio context did not start', error));
    } catch (error) {
      console.warn('talk: the audio context did not start', error);
    }
  }

  function makeController() {
    // The entry tap's gesture unlocked this context already when the browser gates audio on one; the resume here
    // covers a start from the button, and the one after the microphone opens covers a permission prompt's gesture.
    const context = window.talkAudioContext || new AudioContext({sampleRate: TALK_OUT_RATE});
    resumeAudio(context);
    audio = {context};
    return createTalkController({
      table: window.TALK_TABLE,
      fetchFn: (path, init) => fetch(path, init),
      openSocket: (url) => new WebSocket(url),
      relayUrl: (path) => talkRelayUrl(location.origin, path, localStorage.getItem(ACCESS_KEY_NAME)),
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

  // `talk=1` is the mode flag: written while the tab is the visible one, removed when the person leaves it, and put
  // back after a session switch rewrites the address. A reload with the flag lands on the tab through the boot hook.
  function writeTalkParam(on) {
    const url = new URL(location.href);
    if ((url.searchParams.get(TALK_TALK_PARAM) === '1') === on) return;
    if (on) url.searchParams.set(TALK_TALK_PARAM, '1');
    else url.searchParams.delete(TALK_TALK_PARAM);
    history.replaceState(history.state, '', url.href);
  }

  function showPanel() {
    talkVisible = true;
    panel.classList.remove('hidden');
    writeTalkParam(true);
    refreshStartRows();
    window.talkTrial?.show();
    // A talk paused for the hidden tab resumes here only while the browser page itself is visible; the browser's
    // own visibility rule is unchanged and keeps its say through the visibilitychange handler below.
    if (document.visibilityState === 'visible' && controller) controller.resume().catch(reportError);
  }

  function hidePanel() {
    talkVisible = false;
    panel.classList.add('hidden');
    writeTalkParam(false);
    window.talkTrial?.hide();
    // The microphone must not run while the Talk surface is invisible; pause() is a no-op unless listening.
    if (controller) controller.pause();
  }

  // Starts the talk with the configured session as chief. A configured session whose open is known to have failed
  // refuses the start, and a microphone the browser blocks or the person refuses ends it on the start screen,
  // which offers the one button to try again; a running talk makes a repeated start a no-op.
  async function start() {
    if (controller) return;
    if (chiefOpenFailed) return showNotice(text.notice.chiefUnavailable);
    // A notice left by an earlier start (a blocked microphone) does not describe this one.
    hideNotice();
    controller = makeController();
    screen.start.hidden = true;
    screen.main.hidden = false;
    // The parked line rides the actions strip, outside the live view's scroll: it stays on screen while the talk runs.
    screen.parkedNote.hidden = false;
    screen.toggle.textContent = text.button.end;
    screen.toggle.disabled = false;
    timer = setInterval(() => controller.tick(), TALK_TICK_MS);
    const started = await controller.start(TALK_SESSION);
    // A start that lands while the browser page is hidden pauses at once, as a visibilitychange would have. An end
    // during the microphone's wait already dropped the controller, so the check reads it again.
    if (controller && document.visibilityState === 'hidden') controller.pause();
    if (started === true) {
      // The microphone's answer can carry a fresh gesture (the permission prompt's allow): the playback resumes on it.
      resumeAudio(audio.context);
    } else if (started === false) {
      // The microphone refused or is blocked: no talk holds the screen, and its notice names the cause and the fix.
      end();
    }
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
    screen.parkedNote.hidden = true;
    screen.toggle.textContent = text.button.start;
    refreshStartRows();
  }

  // Opens the configured session through the page's own open. With no session open, switchSession navigates to the
  // session's URL and drops the talk mode, so that case takes openSession, which lands in place: the shell's boot uses
  // it for the same URL. The promise settles when the open does: it landed, failed, or was superseded by a newer open.
  // Entries that arrive meanwhile share it.
  function openChief() {
    if (!chiefOpen) {
      const open = SESSION_ID === null ? openSession(TALK_SESSION, null, true) : switchSession(TALK_SESSION);
      chiefOpen = Promise.resolve(open).catch(reportError)
        .finally(() => { chiefOpen = null; });
    }
    return chiefOpen;
  }

  // A landed open of the configured session ends the refusal. The notice goes only when it is the refusal's own line.
  function clearChiefOpenFailed() {
    if (!chiefOpenFailed) return;
    chiefOpenFailed = false;
    if (screen.notice.textContent === text.notice.chiefUnavailable) hideNotice();
  }

  // The entry's route to the configured session. It resolves true when the configured session is the open one once the
  // route settles, so the talk may proceed on this page. It resolves false when the page itself is navigating to the
  // configured session's URL, which replays the entry there, and when the open did not land: a failed open keeps the
  // session-open failure behavior and never falls back to a picker.
  function routeToChiefSession(source) {
    if (SESSION_ID === TALK_SESSION) return Promise.resolve(true);
    // A shell whose URL names the configured session is still opening it at boot; the entry's own open takes that
    // open over, so no wait outlives a failed open. Any other shell navigates to the configured session's URL.
    if (SESSION_ID === null && new URL(location.href).searchParams.get('session') !== TALK_SESSION) {
      location.href = '/?session=' + encodeURIComponent(TALK_SESSION) +
        '&talk=1&from=' + encodeURIComponent(source || '');
      return Promise.resolve(false);
    }
    return openChief().then(() => SESSION_ID === TALK_SESSION);
  }

  // Whether the browser has already refused the microphone: only 'denied' keeps the start off; 'prompt' and
  // 'granted' both start, and an API that cannot answer leaves the decision to the start's own request.
  async function micDenied() {
    if (typeof navigator === 'undefined' || typeof navigator.permissions?.query !== 'function') return false;
    try {
      return (await navigator.permissions.query({name: 'microphone'})).state === 'denied';
    } catch (error) {
      reportError(error);
      return false;
    }
  }

  // An entry gesture — the header tab, the sidebar link or the home card — starts the talk by itself; a browser
  // that has not decided the microphone raises its own prompt at the start. The route lands the configured session
  // first, so the start never waits on the session list.
  async function maybeAutoStart() {
    if (controller) return;
    if (await micDenied()) {
      showNotice(text.notice.micBlocked);
      return;
    }
    // A Chat tap during the waits above hid the tab with no controller to pause: the microphone then stays off.
    if (!talkVisible || controller) return;
    start().catch((error) => {
      reportError(error);
      showNotice(error.message);
    });
  }

  // openTalkTab calls this after the switch lands: the entry first makes sure the configured session is the open
  // one, then a known entry source is the gesture that may start the talk by itself, and a running talk makes a
  // repeated entry a no-op.
  globalThis.talkEnter = function (source) {
    if (controller) return;
    // The trial takes the entry on its own session; every other entry runs today's talk.
    if (window.talkTrial?.enter(source)) return;
    routeToChiefSession(source).then((routed) => {
      if (routed && TALK_ENTRY_SOURCES.includes(source)) maybeAutoStart().catch(reportError);
    }).catch(reportError);
  };

  // The trial's screen takes the tab from today's talk, which must not keep its microphone behind it.
  globalThis.talkEndToday = function () {
    if (controller) end();
  };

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
    // Resume on a visible page only while the talk tab is the shown one; a hidden tab's own onShow resumes it.
    else if (talkVisible) controller.resume().catch(reportError);
  });
  // The displayed session can change under the start screen (a sidebar pick, a switch that keeps the tab, a
  // create): the chief row follows the name the page shows for the configured session. A session switch also
  // rewrites the address without the mode flag, so the flag is put back while the tab stays the visible one.
  document.addEventListener('charliebot:active-session-changed', () => {
    // The welcome reset (no session) empties the page's main column, the talk tab with it. The surface is gone, so a
    // running talk ends here: the microphone does not run while the Talk surface is invisible.
    if (SESSION_ID === null) {
      talkVisible = false;
      if (controller) end();
      return;
    }
    if (SESSION_ID === TALK_SESSION) clearChiefOpenFailed();
    if (talkVisible) refreshStartRows();
  });
  // The page reports an open that failed for good (not one a newer open superseded). Only the configured session's
  // failure refuses the start; a failure of another session leaves the start as it was.
  document.addEventListener('charliebot:session-open-failed', (event) => {
    if (event.detail.sessionId !== TALK_SESSION) return;
    chiefOpenFailed = true;
    showNotice(text.notice.chiefUnavailable);
  });
  document.addEventListener('charliebot:session-rendered', (event) => {
    // A paint of the configured session that lands ends a refusal left by its failed paint: the retry shows it.
    if (event.detail.sessionId === TALK_SESSION) clearChiefOpenFailed();
    if (talkVisible) refreshStartRows();
  });
  document.addEventListener('charliebot:session-switched', () => {
    if (!talkVisible) return;
    refreshStartRows();
    writeTalkParam(true);
  });

  fillStartScreen();
  registerTab({
    id: 'talk',
    showsChat: false,
    fullScreenOnMobile: false,
    keepOnSessionSwitch: true,
    onShow: showPanel,
    onHide: hidePanel,
  });
})();

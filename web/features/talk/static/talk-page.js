// The talk tab's adapter: binds the controller to the #tab-talk panel of the session page, the microphone, the
// speaker, the browser's storage and the page's visibility. The tab keeps the standalone page's safety contract —
// the parked test, the exact yes, the send once — through the same modules; this file owns only the screen, the
// entries and the mode state. The send target is the server's configured default session (window.TALK_SESSION),
// fixed for the page's run: an entry opens that session first, and browsing other sessions never moves it.
const TALK_PARKED_KEY = 'charliebot-talk-parked-confirmed';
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
  parkedTitle: 'Parked test',
  parkedRequired: 'Required',
  parkedConfirmed: 'Confirmed',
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
    parkedStatus: $('talk-parked-status'),
    chiefName: $('talk-chief-name'),
    chiefText: $('talk-chief-text'),
    chiefStatus: $('talk-chief-status'),
    parked: $('talk-parked'),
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

  // The start screen's cards name the configured session, the parked test and the microphone. The send target is
  // the configured session whatever is open, so the start button waits only on the parked test.
  function refreshStartRows() {
    const name = chiefSessionName() || TALK_SESSION;
    screen.chiefName.textContent = name;
    screen.chiefText.textContent = TALK_CARD_COPY.chiefText;
    setStatusPill(screen.chiefStatus, TALK_CARD_COPY.chiefDefault, 'ok');
    const parkedOk = screen.parked.checked;
    setStatusPill(screen.parkedStatus,
      parkedOk ? TALK_CARD_COPY.parkedConfirmed : TALK_CARD_COPY.parkedRequired, parkedOk ? 'ok' : 'warn');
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
    $('talk-parked-note').textContent = text.start.parked;
    $('talk-mic-title').textContent = TALK_CARD_COPY.micTitle;
    $('talk-mic-text').textContent = TALK_CARD_COPY.micText;
    $('talk-parked-title').textContent = TALK_CARD_COPY.parkedTitle;
    $('talk-parked-label').textContent = text.start.parkedConfirm;
    $('talk-chief-label').textContent = text.start.chief;
    $('talk-pending-rule').textContent = TALK_CARD_COPY.pendingRule;
    screen.parked.checked = localStorage.getItem(TALK_PARKED_KEY) === '1';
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

  // A notice describes the state that raised it. It stays until the page talks again or recovers from offline, so a
  // refusal does not stay on the screen through the next reply.
  function showState(line, key) {
    const previous = screen.state.dataset.key;
    screen.state.textContent = line;
    screen.state.dataset.key = key;
    screen.retry.hidden = key !== 'offline';
    syncPending(key);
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
    // A talk paused for the hidden tab resumes here only while the browser page itself is visible; the browser's
    // own visibility rule is unchanged and keeps its say through the visibilitychange handler below.
    if (document.visibilityState === 'visible' && controller) controller.resume().catch(reportError);
  }

  function hidePanel() {
    talkVisible = false;
    panel.classList.add('hidden');
    writeTalkParam(false);
    // The microphone must not run while the Talk surface is invisible; pause() is a no-op unless listening.
    if (controller) controller.pause();
  }

  // Starts the talk with the configured session as chief. An unconfirmed parked test is shown on the screen and
  // stops the start, and so does a configured session whose open is known to have failed; a running talk makes a
  // repeated start a no-op.
  async function start() {
    if (controller) return;
    if (!screen.parked.checked) return showNotice(text.start.parkedNeeded);
    if (chiefOpenFailed) return showNotice(text.notice.chiefUnavailable);
    localStorage.setItem(TALK_PARKED_KEY, '1');
    controller = makeController();
    screen.start.hidden = true;
    screen.main.hidden = false;
    screen.toggle.textContent = text.button.end;
    screen.toggle.disabled = false;
    timer = setInterval(() => controller.tick(), TALK_TICK_MS);
    await controller.start(TALK_SESSION);
    // A start that lands while the browser page is hidden pauses at once, as a visibilitychange would have.
    if (document.visibilityState === 'hidden') controller.pause();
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

  // An entry gesture — the header tab, the sidebar link or the home card — starts the talk by itself only when the
  // parked test is confirmed and the microphone is already allowed; otherwise the start screen waits for the
  // person. The route lands the configured session first, so the start never waits on the session list.
  async function maybeAutoStart() {
    if (controller) return;
    if (localStorage.getItem(TALK_PARKED_KEY) !== '1') return;
    let status;
    try {
      status = await navigator.permissions.query({name: 'microphone'});
    } catch (error) {
      reportError(error);
      return;
    }
    if (status.state !== 'granted') return;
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
    routeToChiefSession(source).then((routed) => {
      if (routed && TALK_ENTRY_SOURCES.includes(source)) maybeAutoStart().catch(reportError);
    }).catch(reportError);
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
  screen.parked.addEventListener('change', refreshStartRows);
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

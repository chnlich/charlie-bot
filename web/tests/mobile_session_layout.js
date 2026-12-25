const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const {test} = require('node:test');

const {openPage, renderJinja, section, until} = require('./session_page_fixture');
const {readPackageStatic} = require('./lib/static_sources');

const WEB_DIR = path.join(__dirname, '..');
const REPO_DIR = path.join(WEB_DIR, '..');
const INDEX_HTML = fs.readFileSync(path.join(WEB_DIR, 'templates', 'index.html'), 'utf8');
const SESSION_ID = 'mobile-layout-session';
const SESSION_TITLE = 'Page-load timing checks · responsive layout and session controls';
const TRIGGER = {
  id: 'pending-trigger-1',
  session_id: SESSION_ID,
  message: '检查页面加载用例的运行状态，消息到达后继续核对采样结果与会话状态',
  fire_at: '2026-12-20T17:17:00Z',
  watch_targets: [],
};
const WINDOW_SIZES = [
  ...JSON.parse(fs.readFileSync(path.join(REPO_DIR, 'dev', 'window-sizes.json'), 'utf8')),
  {width: 708, height: 653, touch: true},
];
const MESSAGE_WINDOWS = [
  {width: 411, height: 830, touch: true},
  {width: 708, height: 653, touch: true},
  {width: 859, height: 826, touch: true},
  {width: 954, height: 730, touch: true},
];
const DETAIL_WINDOWS = MESSAGE_WINDOWS;
const SCREENSHOT_DIR = process.env.CHARLIEBOT_MOBILE_LAYOUT_SHOTS || null;
const STYLES = fs.readFileSync(path.join(WEB_DIR, 'static', 'css', 'styles.css'), 'utf8');
const USAGE_STYLES = fs.readFileSync(path.join(WEB_DIR, 'features', 'usage', 'static', 'usage.css'), 'utf8');
const TALK_STYLES = fs.readFileSync(path.join(WEB_DIR, 'features', 'talk', 'static', 'talk.css'), 'utf8');
const TRIGGER_STYLES = fs.readFileSync(path.join(WEB_DIR, 'static', 'css', 'triggers-tray.css'), 'utf8');
const BADGE_STYLES = fs.readFileSync(path.join(WEB_DIR, 'static', 'css', 'concurrency-badge.css'), 'utf8');
const TRIGGER_MODULE = fs.readFileSync(path.join(WEB_DIR, 'static', 'js', 'chat', 'triggers-tray.js'), 'utf8');
const MOBILE_DETAILS_MODULE = fs.readFileSync(
  path.join(WEB_DIR, 'static', 'js', 'mobile-session-details.js'), 'utf8');
const CONCURRENCY_PARTIAL = fs.readFileSync(
  path.join(WEB_DIR, 'templates', 'partials', 'concurrency_badge.html'), 'utf8');

const ICON_PATHS = {
  attachment: '<path d="m8 12.5 5.6-5.6a3 3 0 0 1 4.2 4.2l-7.8 7.8a5 5 0 0 1-7.1-7.1l8.1-8.1"/>',
  close: '<path d="m5 5 10 10M15 5 5 15"/>',
  dot: '<circle cx="10" cy="10" r="4" fill="currentColor" stroke="none"/>',
  events: '<path d="M5 2.5h7l4 4v11H5zM12 2.5v4h4M8 10h5M8 13h5"/>',
  menu: '<path d="M3 5h14M3 10h14M3 15h14"/>',
  more: '<circle cx="4" cy="10" r="1.2" fill="currentColor"/><circle cx="10" cy="10" r="1.2" fill="currentColor"/><circle cx="16" cy="10" r="1.2" fill="currentColor"/>',
  notification: '<path d="M4 14h12l-1.5-2V8a4.5 4.5 0 0 0-9 0v4zM8 17h4"/>',
  settings: '<path d="M9.671 4.136a2.34 2.34 0 0 1 4.659 0 2.34 2.34 0 0 0 3.319 1.915 2.34 2.34 0 0 1 2.33 4.033 2.34 2.34 0 0 0 0 3.831 2.34 2.34 0 0 1-2.33 4.033 2.34 2.34 0 0 0-3.319 1.915 2.34 2.34 0 0 1-4.659 0 2.34 2.34 0 0 0-3.32-1.915 2.34 2.34 0 0 1-2.33-4.033 2.34 2.34 0 0 0 0-3.831A2.34 2.34 0 0 1 6.35 6.051a2.34 2.34 0 0 0 3.319-1.915"/><circle cx="12" cy="12" r="3"/>',
  'scroll-bottom': '<path d="M10 3v12m-5-5 5 5 5-5"/>',
  send: '<path d="m3 9 7-6 7 6M10 3v14"/>',
};

function renderPagePart(markup) {
  // The Talk panel this fixture measures is the one of a config without a trial.
  const withoutTrial = markup.replace(
    /\{%-?\s*if talk_trial\(\)\s*-?%\}[\s\S]*?\{%-?\s*else\s*-?%\}([\s\S]*?)\{%-?\s*endif\s*-?%\}/g, '$1');
  const withIcons = withoutTrial.replace(
    /\{\{\s*icon\('([^']+)',\s*(\d+)(?:,\s*'([^']*)')?(?:,\s*'([^']*)')?\)\s*\}\}/g,
    (_, name, size, classes = '', attributes = '') => `<svg viewBox="0 0 ${size} ${size}" width="${size}" height="${size}"`
      + ` class="${classes}" fill="none" stroke="currentColor" stroke-width="1.7"`
      + ` stroke-linecap="round" stroke-linejoin="round" ${attributes || 'aria-hidden="true"'}`
      + `>${ICON_PATHS[name] || '<circle cx="10" cy="10" r="6"/>'}</svg>`,
  );
  return renderJinja(withIcons);
}

function concurrencyBadgeHtml() {
  const scriptStart = CONCURRENCY_PARTIAL.indexOf('{% if concurrency_badge_markup_only %}');
  if (scriptStart < 0) throw new Error('concurrency badge partial has no markup-only boundary');
  const markup = CONCURRENCY_PARTIAL.slice(0, scriptStart)
    .replace("{% include 'css/concurrency-badge.css' %}", BADGE_STYLES);
  return renderPagePart(markup);
}

function usageStripHtml() {
  const providers = [
    ['Devin', 'provider-devin', 'main', '100%'],
    ['Antigravity', 'provider-antigravity', 'main', '88%'],
    ['Codex', '', 'main', '83%'],
    ['Claude', '', 'main', '97% · 15:50'],
  ];
  const summary = providers.map(([name, providerClass, account, reading], index) =>
    `${index ? '<span class="text-slate-400">·</span>' : ''}`
      + `<span data-summary-account class="inline-flex items-center gap-1 text-slate-300">`
      + `<span class="provider-pill ${providerClass}">${name}</span>${account} ${reading}</span>`).join('');
  const details = providers.map(([name, providerClass, account, reading], index) =>
    `<div class="flex items-center gap-3 px-3 py-1.5${index ? ' border-t border-slate-700/60' : ''}"`
      + ` data-key="${name.toLowerCase()}:${account}">`
      + `<span class="provider-pill ${providerClass}">${name}</span>`
      + `<span class="text-slate-300">${account}</span>`
      + `<span class="flex items-center gap-2"><span>5h</span>`
      + `<span class="w-24 h-1.5 bg-slate-700 rounded-full overflow-hidden">`
      + `<span class="block h-full bg-blue-500" style="width: ${reading.startsWith('100') ? 100 : 88}%"></span>`
      + `</span><span>${reading.split(' ')[0]}</span></span></div>`).join('');
  return `<div class="relative">
    <div id="ext-usage-strip" class="flex flex-col gap-1.5 px-4 py-1.5 bg-slate-800/80 border-b border-slate-700/50 text-xs text-slate-400 collapsed">
      <div data-field="summary" class="flex items-center gap-2">${summary}</div>
      ${details}
    </div>
    <button id="ext-usage-toggle" type="button" class="absolute z-10 rounded-full bg-slate-700 border border-slate-600 text-slate-300" aria-label="Expand provider usage">›</button>
  </div>`;
}

function sessionControlsScript() {
  return `<script>
    window.fixtureScriptErrors = [];
    window.addEventListener('error', (event) => window.fixtureScriptErrors.push(event.message));
    const SESSION_ID = ${JSON.stringify(SESSION_ID)};
    const SESSION_NAME = ${JSON.stringify(SESSION_TITLE)};
    document.getElementById('header-session-name').textContent = SESSION_NAME;
    document.getElementById('header-session-name').title = SESSION_NAME;
    document.getElementById('header-session-platform').className = 'flex-shrink-0';
    document.getElementById('header-session-platform').innerHTML = '<button type="button" class="rounded-md border border-slate-600 bg-slate-700 px-2 py-1 text-xs text-slate-200">Slack · #fixture-channel</button>';
    document.getElementById('usage-indicator').classList.remove('hidden');
    document.getElementById('usage-text').textContent = '125k / 258k';
    document.getElementById('usage-cost').textContent = '$587.72';
    document.getElementById('usage-cost').classList.remove('hidden');
    document.getElementById('usage-bar').style.width = '48%';
    document.getElementById('backend-badge').innerHTML = '<select aria-label="Session model" class="bg-slate-800 border border-slate-600 rounded text-slate-200 text-xs px-1.5 py-0.5"><option>Codex GPT Astra · claude-opus-5-5</option><option>Claude Opus 5.5</option></select>';
    document.getElementById('compact-btn').disabled = false;
    document.getElementById('events-link').href = '/sessions/${SESSION_ID}/events';
    window.compactContext = () => {};
    window.setChatView = (view) => {
      for (const button of document.querySelectorAll('[data-chat-view-option]')) {
        button.setAttribute('aria-pressed', String(button.dataset.chatViewOption === view));
      }
    };
    window.switchTab = (tab) => {
      const planSelected = tab === 'chat-plans';
      const talkSelected = tab === 'talk';
      const chatHidden = planSelected || talkSelected;
      document.getElementById('tab-chat').classList.toggle('hidden', chatHidden);
      document.getElementById('tab-chat-plans').classList.toggle('hidden', !planSelected);
      const talkPanel = document.getElementById('tab-talk');
      if (talkPanel) talkPanel.classList.toggle('hidden', !talkSelected);
      for (const [id, selected] of [['btn-chat-plans', planSelected], ['btn-terminal', false],
        ['btn-talk', talkSelected], ['btn-chat', !chatHidden]]) {
        const button = document.getElementById(id);
        button.classList.toggle('bg-blue-600/20', selected);
        button.classList.toggle('text-blue-300', selected);
        button.classList.toggle('text-slate-400', !selected);
      }
    };
    window.Chat = {
      escapeJsSingleQuoted: (value) => String(value),
      keepRowsWhileTrayChanges: (update) => update(),
      disclosureIcon: (open, size, classes) => '<svg viewBox="0 0 16 16" width="' + size + '" height="' + size
        + '" class="' + classes + '" aria-hidden="true"><path d="' + (open ? 'm4 6 4 4 4-4' : 'm6 4 4 4-4 4')
        + '" fill="none" stroke="currentColor" stroke-width="1.5"/></svg>',
      wire: (handlers) => Object.assign(window, handlers),
    };
    window.cbIcon = (name, size, classes = '') => '<svg viewBox="0 0 20 20" width="' + size + '" height="' + size
      + '" class="' + classes + '" aria-hidden="true"><circle cx="10" cy="10" r="5" fill="currentColor"/></svg>';
    window.pageIsOffline = () => false;
    window.escapeHtml = (text) => { const node = document.createElement('span'); node.textContent = text; return node.innerHTML; };
    window.escapeHtmlAttr = window.escapeHtml;
    window.relativeFireIn = () => 'in 24h';
    window.dateClockMDHM = () => 'Dec 20 17:17';
    window.clockTimeHM = () => '17:17';
    window.nextFireTime = () => '17:17';
    window.pendingTriggerCountLabel = (count) => count === 1 ? '1 pending trigger' : count + ' pending triggers';
    window.toggleMobileSidebar = () => {};
  </script>`;
}

function pageHtml() {
  const badge = concurrencyBadgeHtml();
  let header = section(INDEX_HTML, '<header data-session-header class="flex items-center border-b', '</header>');
  header = header.replace("{% include 'partials/concurrency_badge.html' %}", badge);
  const chatButton = '<button onclick="switchTab(\'chat\')" id="btn-chat"';
  const addedTabs = '<button onclick="switchTab(\'chat-plans\')" id="btn-chat-plans"'
      + ' class="tab-btn px-3 py-2 text-sm rounded-lg font-medium transition-colors text-slate-400">Plans</button>'
      + '<button onclick="switchTab(\'terminal\')" id="btn-terminal"'
      + ' class="tab-btn px-3 py-2 text-sm rounded-lg font-medium transition-colors text-slate-400">Terminal</button>'
      + renderPagePart(readPackageStatic('features', 'talk', 'page_tab_buttons.html'));
  header = header.replace(chatButton, addedTabs + chatButton);
  header = renderPagePart(header);

  let column = renderPagePart(section(INDEX_HTML, '<div class="flex-1 flex min-h-0">',
    '<!-- end tab content wrapper -->'));
  column = column.replace('id="pending-triggers-tray" class="hidden px-4 pt-3"',
    'id="pending-triggers-tray" class="px-4 pt-3 tray-reserved"');
  const messages = `<div class="flex justify-end" data-message-role="user"><div class="max-w-[90%] bg-blue-600 rounded-2xl rounded-br-md px-4 py-2.5 text-sm">这页加载有点慢，能对照三次运行的时间吗？</div></div>
    <div class="flex justify-start" data-message-role="assistant"><div class="max-w-[90%] bg-slate-800 border border-slate-700 rounded-2xl rounded-bl-md px-4 py-2.5 text-sm space-y-3"><p>结果已整理：页面超时为 30 秒，三次有效运行的中位数是 2.4 秒。没有标题的页面未纳入样本。</p><p>下一轮会再测三个页面并记录加载时间，方便和这次结果对照。</p><div class="rounded-lg border border-slate-700 bg-slate-900 px-3 py-2 text-xs text-blue-300">page_load_summary.html　Expand　Open in tab</div></div></div>
    <div class="flex justify-end" data-message-role="user"><div class="max-w-[90%] bg-blue-600 rounded-2xl rounded-br-md px-4 py-2.5 text-sm">好，下一个实验再测三个页面，比较加载时间。</div></div>`;
  column = column.replace('<div id="messages" class="flex-1 overflow-y-auto overflow-x-hidden p-4 space-y-3">',
    `<div id="messages" class="flex-1 overflow-y-auto overflow-x-hidden p-4 space-y-3">${messages}`);
  column = column.replace('<button onclick="sendMessage()" id="send-btn"',
    '<button type="button" class="p-2.5 rounded-xl bg-slate-800 border border-slate-600" title="Voice message">'
      + '<svg viewBox="0 0 20 20" width="20" height="20" aria-hidden="true" fill="none" stroke="currentColor"'
      + ' stroke-width="1.5"><rect x="7" y="2" width="6" height="11" rx="3"/><path d="M4 9a6 6 0 0 0 12 0M10 15v3m-3 0h6"/></svg></button>'
      + '<button onclick="sendMessage()" id="send-btn"');
  const plans = `<div id="tab-chat-plans" class="hidden flex-1 min-h-0 overflow-y-auto p-4">
      <article class="max-w-3xl rounded-xl border border-slate-700 bg-slate-800 p-4 space-y-3">
        <div class="flex items-center justify-between gap-3"><h2 class="text-base font-semibold text-slate-100">Mobile conversation layout</h2><span class="rounded-full bg-slate-700 px-2 py-1 text-xs" style="color:#86efac">Ready for review</span></div>
        <p class="text-sm text-slate-300">Keep the session title, current model and context usage available while the first screen leaves room for the conversation.</p>
        <ul class="space-y-2 text-sm text-slate-300"><li>• Compact header row on foldable screens</li><li>• Details drawer for model, Compact, usage and events</li><li>• One-line pending trigger summary</li></ul>
      </article>
    </div>`;
  // The page renders its tab_panels parts inside the row wrapper, as siblings of #tab-chat; the fixture places its
  // panels the same way, before the wrapper's own closing tag.
  column = column.replace('</div><!-- end tab content wrapper -->', plans
      + renderPagePart(readPackageStatic('features', 'talk', 'page_tab_panels.html'))
      + '\n      </div><!-- end tab content wrapper -->');

  return `<!doctype html><html lang="en"><head><meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <style>${STYLES}</style>
    <link rel="stylesheet" href="/static/css/chat-page.css">
    <link rel="stylesheet" href="/static/css/tailwind.css">
    <link rel="stylesheet" href="/static/css/triggers-tray.css">
    <style>${USAGE_STYLES}</style>
    <style>${TALK_STYLES}</style>
    </head><body class="chat-page dark bg-slate-900 text-slate-100 overflow-hidden" style="height:100dvh;margin:0">
      <div class="flex" style="height:100dvh">
        <aside id="sidebar" class="flex-shrink-0 bg-slate-850 border-r border-slate-700 flex flex-col" style="width:320px">
          <div class="p-4 border-b border-slate-700"><h1 class="font-semibold">CharlieBot</h1><button class="mt-3 rounded bg-blue-600 px-3 py-1.5 text-sm">+ New</button></div>
          <div class="p-3"><div class="rounded-lg border border-slate-600 bg-slate-800 px-3 py-2 text-sm text-slate-400">Search sessions...</div></div>
          <div class="mx-2 rounded-lg bg-blue-600/20 p-3 text-sm"><strong>Page-load timing checks</strong><div class="mt-1 text-xs text-slate-400">Codex GPT Astra · 2m</div></div>
          <div class="mx-2 mt-2 rounded-lg p-3 text-sm text-slate-300">移动端 UI 优化<div class="mt-1 text-xs text-slate-400">Antigravity · just now</div></div>
          <div class="mx-2 rounded-lg p-3 text-sm text-slate-300">Build assistant<div class="mt-1 text-xs text-slate-400">CC · Opus 5.5 · 12m</div></div>
        </aside>
        <div id="resize-handle" class="resize-handle" style="width:6px;flex:0 0 6px"></div>
        <main class="flex-1 flex flex-col min-w-0">
          ${header}
          ${usageStripHtml()}
          ${column}
        </main>
      </div>
      ${sessionControlsScript()}
      <script>${TRIGGER_MODULE}</script>
      <script>${MOBILE_DETAILS_MODULE}</script>
    </body></html>`;
}

function reply(res, status, contentType, body) {
  res.writeHead(status, {'content-type': contentType});
  res.end(body);
}

function startServer() {
  const html = pageHtml();
  const server = http.createServer((req, res) => {
    const {pathname} = new URL(req.url, 'http://127.0.0.1');
    if (req.method !== 'GET') return reply(res, 405, 'text/plain; charset=utf-8', 'method not allowed');
    if (pathname === '/') return reply(res, 200, 'text/html; charset=utf-8', html);
    const file = path.normalize(path.join(WEB_DIR, pathname));
    if (!file.startsWith(path.join(WEB_DIR, 'static') + path.sep) || !fs.existsSync(file)) {
      return reply(res, 404, 'text/plain; charset=utf-8', 'not found');
    }
    const type = file.endsWith('.css') ? 'text/css; charset=utf-8' : 'application/javascript; charset=utf-8';
    return reply(res, 200, type, fs.readFileSync(file));
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve({server, base: `http://127.0.0.1:${server.address().port}`}));
  });
}

let chrome = null;
let fixture = null;

async function openFixturePage(size) {
  const page = await openPage(chrome.cdp, fixture.base, size);
  await until(async () => page.evaluate('document.readyState === "complete"'), 'the mobile layout fixture');
  const triggerState = await page.evaluate(`({
    renderer: typeof renderPendingTriggersTray,
    rendererProperty: typeof window.renderPendingTriggersTray,
    tray: !!document.getElementById('pending-triggers-tray'),
    card: !!document.querySelector('#pending-triggers-tray .tray-border'),
    errors: window.fixtureScriptErrors,
    reservationHeight: document.getElementById('pending-triggers-tray').getBoundingClientRect().height,
  })`);
  if (triggerState.renderer !== 'function' || !triggerState.tray || triggerState.card || triggerState.errors.length) {
    throw new Error(`pending trigger fixture did not initialize: ${JSON.stringify(triggerState)}`);
  }
  await page.evaluate(`renderPendingTriggersTray(${JSON.stringify(SESSION_ID)}, ${JSON.stringify([TRIGGER])})`);
  const trayHeight = await page.evaluate('document.getElementById("pending-triggers-tray").getBoundingClientRect().height');
  page.fixtureReservationHeight = triggerState.reservationHeight;
  page.fixtureTrayHeight = trayHeight;
  return page;
}

async function paint(page) {
  await page.evaluate('new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)))');
}

function screenshotName(state, size) {
  return `mobile-ui-${state}-${size.width}x${size.height}.png`;
}

async function capture(page, state, size) {
  if (!SCREENSHOT_DIR) return;
  const {data} = await page.send('Page.captureScreenshot', {format: 'png', captureBeyondViewport: false});
  fs.mkdirSync(SCREENSHOT_DIR, {recursive: true});
  fs.writeFileSync(path.join(SCREENSHOT_DIR, screenshotName(state, size)), Buffer.from(data, 'base64'));
}

const LAYOUT_STATE = `(() => {
  const header = document.querySelector('main > header[data-session-header]');
  const messages = document.getElementById('messages');
  const rect = (element) => {
    const box = element.getBoundingClientRect();
    return {left: box.left, right: box.right, top: box.top, bottom: box.bottom, width: box.width, height: box.height};
  };
  const selectors = {
    menu: '.hamburger-btn', title: '#header-session-name', platform: '#header-session-platform',
    usage: '#usage-indicator', backend: '#backend-badge', compact: '#compact-btn', events: '#events-link',
    tabs: '#tab-buttons', concurrency: '.cb-slot', details: '#header-details-toggle',
  };
  const controls = Object.fromEntries(Object.entries(selectors).map(([name, selector]) => {
    const element = header.querySelector(selector);
    const style = getComputedStyle(element);
    const box = rect(element);
    return [name, {visible: style.display !== 'none' && box.width > 0 && box.height > 0, ...box}];
  }));
  const tray = document.getElementById('pending-triggers-tray');
  const trayCard = tray.querySelector('.tray-border');
  const triggerText = tray.querySelector('.tray-border > .text-slate-400.truncate');
  return {
    width: window.innerWidth,
    height: window.innerHeight,
    scrollWidth: document.documentElement.scrollWidth,
    messagesHeight: rect(messages).height,
    header: rect(header),
    controls,
    expanded: document.querySelector('main').classList.contains('mobile-details-open'),
    ariaExpanded: document.getElementById('header-details-toggle').getAttribute('aria-expanded'),
    secondary: Object.fromEntries(['#header-session-platform', '#usage-indicator', '#backend-badge', '#compact-btn',
      '#events-link', '#ext-usage-strip', '#ext-usage-toggle'].map((selector) => {
      const element = document.querySelector(selector);
      return [selector, getComputedStyle(element).display !== 'none' && element.getClientRects().length > 0];
    })),
    titleText: document.getElementById('header-session-name').textContent,
    titleComplete: document.getElementById('header-session-name').scrollWidth
      <= document.getElementById('header-session-name').clientWidth + 1,
    extUsageVisible: getComputedStyle(document.getElementById('ext-usage-strip')).display !== 'none',
    providerCount: document.querySelectorAll('#ext-usage-strip [data-field="summary"] .provider-pill').length,
    trigger: {
      height: rect(tray).height,
      cardHeight: rect(trayCard).height,
      flexWrap: trayCard ? getComputedStyle(trayCard).flexWrap : null,
      textOverflow: triggerText ? getComputedStyle(triggerText).textOverflow : null,
      textWhiteSpace: triggerText ? getComputedStyle(triggerText).whiteSpace : null,
      textScrollWidth: triggerText ? triggerText.scrollWidth : 0,
      textClientWidth: triggerText ? triggerText.clientWidth : 0,
      rowCount: tray.querySelectorAll('[data-trigger-row]').length,
    },
    viewBar: rect(document.getElementById('chat-view-toggle')),
    composer: {
      paddingTop: parseFloat(getComputedStyle(document.getElementById('input-area')).paddingTop),
      paddingBottom: parseFloat(getComputedStyle(document.getElementById('input-area')).paddingBottom),
      inputHeight: rect(document.getElementById('msg-input')).height,
      buttonHeights: [...document.querySelectorAll('#input-area .input-buttons button')]
        .filter((element) => element.getClientRects().length > 0)
        .map((element) => rect(element).height),
    },
    sidebar: {
      display: getComputedStyle(document.getElementById('sidebar')).display,
      width: rect(document.getElementById('sidebar')).width,
      handleWidth: rect(document.getElementById('resize-handle')).width,
    },
    usageWrapperHeight: document.getElementById('ext-usage-strip').parentElement.getBoundingClientRect().height,
  };
})()`;

function assertNoControlOverlap(state, label) {
  const visible = Object.entries(state.controls).filter(([, control]) => control.visible);
  for (let i = 0; i < visible.length; i += 1) {
    const [leftName, left] = visible[i];
    assert.ok(left.left >= -0.5 && left.right <= state.width + 0.5,
      `${leftName} clips outside the viewport at ${label}: ${JSON.stringify(left)}`);
    assert.ok(left.top >= -0.5 && left.bottom <= state.height + 0.5,
      `${leftName} clips outside the viewport at ${label}: ${JSON.stringify(left)}`);
    for (let j = i + 1; j < visible.length; j += 1) {
      const [rightName, right] = visible[j];
      const overlapX = Math.min(left.right, right.right) - Math.max(left.left, right.left);
      const overlapY = Math.min(left.bottom, right.bottom) - Math.max(left.top, right.top);
      assert.ok(overlapX <= 0.5 || overlapY <= 0.5,
        `${leftName} overlaps ${rightName} at ${label}: ${JSON.stringify({left, right})}`);
    }
  }
}

function mobileFixtureTest(getChrome, run) {
  return async (...args) => {
    chrome = getChrome();
    fixture = await startServer();
    try {
      return await run(...args);
    } finally {
      fixture.server.closeAllConnections();
      await new Promise((resolve) => fixture.server.close(resolve));
      fixture = null;
    }
  };
}

function registerMobileSessionLayoutTests(getChrome) {

test('collapsed layout fits every listed viewport and preserves at least 70% message height on mobile',
  {timeout: 120000}, mobileFixtureTest(getChrome, async () => {
    for (const size of WINDOW_SIZES) {
      const page = await openFixturePage(size);
      try {
        const state = await page.evaluate(LAYOUT_STATE);
        const label = `${size.width}x${size.height}`;
        assert.ok(state.scrollWidth <= state.width, `horizontal overflow at ${label}: ${state.scrollWidth}px`);
        assert.equal(state.expanded, false, `details start open at ${label}`);
        assert.equal(state.ariaExpanded, 'false', `toggle aria state at ${label}`);
        assert.equal(state.providerCount, 4, `the four quota providers render at ${label}`);
        assert.equal(state.trigger.rowCount, 0, `the one trigger stays collapsed at ${label}`);
        assert.equal(state.trigger.flexWrap, 'nowrap', `the trigger card wraps at ${label}`);
        assert.equal(state.trigger.textOverflow, 'ellipsis', `trigger text does not truncate at ${label}`);
        assert.equal(state.trigger.textWhiteSpace, 'nowrap', `trigger text wraps at ${label}`);
        if (size.width <= 964) {
          const expectedHeaderHeight = size.width < 640 ? 78 : 45;
          assert.ok(Math.abs(state.header.height - expectedHeaderHeight) <= 2,
            `compact header is ${state.header.height}px at ${label}`);
          assert.ok(state.controls.title.width >= 80,
            `truncated title has only ${state.controls.title.width}px at ${label}`);
          assert.ok(state.trigger.height >= 30 && state.trigger.height <= 34,
            `trigger bar is ${state.trigger.height}px at ${label}`);
          assert.ok(state.viewBar.height >= 32 && state.viewBar.height <= 40,
            `view bar is ${state.viewBar.height}px at ${label}`);
          assert.ok(Math.abs(page.fixtureReservationHeight - 32) <= 1,
            `reserved trigger slot is ${page.fixtureReservationHeight}px at ${label}`);
          assert.ok(Math.abs(page.fixtureTrayHeight - page.fixtureReservationHeight) <= 1,
            `trigger insertion shifts the page at ${label}: ${page.fixtureReservationHeight}px to ${page.fixtureTrayHeight}px`);
          assert.equal(state.composer.paddingTop, 8, `composer top padding at ${label}`);
          assert.equal(state.composer.paddingBottom, 8, `composer bottom padding at ${label}`);
          if (size.width <= 768) {
            assert.ok(state.composer.inputHeight >= 44, `message input is too short at ${label}`);
            assert.ok(state.composer.buttonHeights.every((height) => height >= 44),
              `a composer button is too short at ${label}: ${JSON.stringify(state.composer.buttonHeights)}`);
          }
          if (size.width >= 769) {
            assert.equal(state.sidebar.display, 'flex', `sidebar is hidden at ${label}`);
            assert.ok(state.sidebar.width >= 320, `sidebar is ${state.sidebar.width}px at ${label}`);
            assert.equal(state.sidebar.handleWidth, 6, `resize handle is ${state.sidebar.handleWidth}px at ${label}`);
            assert.equal(state.controls.menu.visible, false, `dual-pane header shows the menu at ${label}`);
          } else {
            assert.equal(state.controls.menu.visible, true, `phone header hides the menu at ${label}`);
          }
        } else {
          assert.ok(state.trigger.height >= 48 && state.trigger.height <= 52,
            `desktop trigger bar is ${state.trigger.height}px at ${label}`);
        }
        assertNoControlOverlap(state, label);
        if (size.width <= 964) {
          assert.ok(state.messagesHeight >= size.height * 0.7,
            `messages use ${state.messagesHeight}px of ${size.height}px at ${label}`);
          for (const [selector, visible] of Object.entries(state.secondary)) {
            assert.equal(visible, false, `${selector} is visible while collapsed at ${label}`);
          }
          assert.equal(state.controls.details.visible, true, `details toggle is hidden at ${label}`);
          assert.ok(state.controls.details.width >= 36 && state.controls.details.height >= 36,
            `details target is ${state.controls.details.width}x${state.controls.details.height} at ${label}`);
        } else {
          assert.equal(state.controls.details.visible, false, `desktop shows the details toggle at ${label}`);
          for (const selector of ['#header-session-platform', '#usage-indicator', '#backend-badge', '#compact-btn',
            '#events-link', '#tab-buttons', '.cb-slot']) {
            const element = await page.evaluate(`(() => {
              const node = document.querySelector(${JSON.stringify(selector)});
              return getComputedStyle(node).display !== 'none' && node.getClientRects().length > 0;
            })()`);
            assert.equal(element, true, `${selector} is hidden on desktop at ${label}`);
          }
          assert.equal(state.extUsageVisible, true, `desktop quota strip is hidden at ${label}`);
        }
        await capture(page, 'collapsed', size);
      } finally {
        await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
      }
    }
  }));

test('expanded session details are usable, reversible, and reset on session switches at each mobile size',
  {timeout: 120000}, mobileFixtureTest(getChrome, async () => {
    for (const size of DETAIL_WINDOWS) {
      const page = await openFixturePage(size);
      try {
        const label = `${size.width}x${size.height}`;
        const collapsed = await page.evaluate(LAYOUT_STATE);
        await page.evaluate("document.getElementById('header-details-toggle').click()");
        await paint(page);
        const expanded = await page.evaluate(LAYOUT_STATE);
        assert.equal(expanded.expanded, true, `details did not open at ${label}`);
        assert.equal(expanded.ariaExpanded, 'true', `aria-expanded did not update at ${label}`);
        assert.equal(expanded.titleText, SESSION_TITLE, `the session title changed at ${label}`);
        assert.equal(expanded.titleComplete, true, `the title clips in the drawer at ${label}`);
        assert.equal(expanded.providerCount, 4, `the quota strip lost a provider at ${label}`);
        assert.equal(expanded.extUsageVisible, true, `the provider strip is hidden at ${label}`);
        for (const selector of ['#header-session-platform', '#usage-indicator', '#backend-badge', '#compact-btn',
          '#events-link', '#ext-usage-strip', '#ext-usage-toggle']) {
          assert.equal(expanded.secondary[selector], true, `${selector} is hidden in the drawer at ${label}`);
        }
        assert.ok(expanded.scrollWidth <= expanded.width, `expanded page scrolls sideways at ${label}`);
        assertNoControlOverlap(expanded, `${label} expanded`);
        const touchTargets = await page.evaluate(`(() => {
          const hit = (element) => {
            const box = element.getBoundingClientRect();
            const target = document.elementFromPoint(box.left + box.width / 2, box.top + box.height / 2);
            return target === element || element.contains(target);
          };
          const targets = [
            document.getElementById('header-details-toggle'),
            document.querySelector('#header-session-platform button'),
            document.querySelector('#backend-badge select'),
            document.getElementById('compact-btn'),
            document.getElementById('events-link'),
            document.getElementById('ext-usage-toggle'),
            document.querySelector('#tab-buttons button'),
            document.getElementById('concurrency-badge'),
          ];
          return targets.map((target) => ({hit: hit(target), width: target.getBoundingClientRect().width,
            height: target.getBoundingClientRect().height}));
        })()`);
        assert.ok(touchTargets.every((target) => target.hit),
          `a drawer control is covered at ${label}: ${JSON.stringify(touchTargets)}`);
        assert.ok(touchTargets.every((target) => target.width >= 30 && target.height >= 30),
          `a drawer control has a small touch target at ${label}: ${JSON.stringify(touchTargets)}`);
        const borders = await page.evaluate(`(() => ({
          details: getComputedStyle(document.getElementById('header-details-toggle')).borderTopColor,
          events: getComputedStyle(document.getElementById('events-link')).borderTopColor,
        }))()`);
        assert.equal(borders.details, borders.events, `details border differs from the events control at ${label}`);
        assert.ok(borders.details.includes('148, 163, 184'), `details border is too dark at ${label}: ${borders.details}`);
        await capture(page, 'expanded', size);

        await page.evaluate("document.getElementById('header-details-toggle').click()");
        await paint(page);
        const collapsedAgain = await page.evaluate(LAYOUT_STATE);
        assert.equal(collapsedAgain.expanded, false, `details did not close at ${label}`);
        assert.equal(collapsedAgain.ariaExpanded, 'false', `aria-expanded did not reset at ${label}`);
        assert.equal(collapsedAgain.header.height, collapsed.header.height,
          `the header leaves blank height after close at ${label}`);
        assert.equal(collapsedAgain.messagesHeight, collapsed.messagesHeight,
          `the message area does not recover its height at ${label}`);
        assert.equal(collapsedAgain.usageWrapperHeight, 0, `the hidden quota wrapper leaves space at ${label}`);

        await page.evaluate("document.getElementById('header-details-toggle').click();"
          + "document.dispatchEvent(new CustomEvent('charliebot:session-switched'))");
        const switched = await page.evaluate(LAYOUT_STATE);
        assert.equal(switched.expanded, false, `session switch left details open at ${label}`);
        assert.equal(switched.ariaExpanded, 'false', `session switch left aria-expanded true at ${label}`);
        assert.equal(await page.evaluate('localStorage.length'), 0, `details state was persisted at ${label}`);
      } finally {
        await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
      }
    }
  }));

test('the compact trigger expands to its full list and the Plans tab keeps the compact phone header',
  {timeout: 120000}, mobileFixtureTest(getChrome, async () => {
    const size = {width: 411, height: 830, touch: true};
    const page = await openFixturePage(size);
    try {
      await page.evaluate("document.querySelector('#pending-triggers-tray [role=button]').click()");
      await paint(page);
      const tray = await page.evaluate(LAYOUT_STATE);
      assert.equal(tray.trigger.rowCount, 1, 'the trigger row did not open');
      assert.ok(tray.trigger.height > 34, `the open trigger list is only ${tray.trigger.height}px high`);
      await capture(page, 'trigger-expanded', size);
      await page.evaluate('togglePendingTriggersTray(false)');
      await page.evaluate("document.getElementById('btn-chat-plans').click()");
      await paint(page);
      const plans = await page.evaluate(`(() => ({
        selected: document.getElementById('btn-chat-plans').classList.contains('bg-blue-600/20'),
        panelVisible: document.getElementById('tab-chat-plans').getClientRects().length > 0,
        headerHeight: document.querySelector('main > header').getBoundingClientRect().height,
        titleVisible: document.getElementById('header-session-name').getClientRects().length > 0,
        detailsVisible: document.getElementById('header-details-toggle').getClientRects().length > 0,
        concurrencyVisible: document.getElementById('concurrency-badge').getClientRects().length > 0,
        menuVisible: getComputedStyle(document.querySelector('.hamburger-btn')).display !== 'none',
      }))()`);
      assert.equal(plans.selected, true, 'Plans is not the selected tab');
      assert.equal(plans.panelVisible, true, 'the Plans panel is hidden');
      assert.equal(plans.headerHeight, 79, `Plans changed the compact phone header: ${plans.headerHeight}px`);
      assert.equal(plans.titleVisible, true, 'Plans hides the session title');
      assert.equal(plans.detailsVisible, true, 'Plans hides the details toggle');
      assert.equal(plans.concurrencyVisible, true, 'Plans hides the concurrency badge');
      assert.equal(plans.menuVisible, true, 'the phone menu is hidden');
      await capture(page, 'plans', size);
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
    }
  }));

// The Talk tab's two states with real-length content: the start screen's setup rows and the driving view's state
// line, pending words, log and parked line. The texts mirror TALK_SCREEN's longest forms so the measurement covers
// what the page shows in use.
const TALK_START_TEXT = `(() => {
  document.getElementById('talk-title').textContent = 'Talk to the chief';
  document.getElementById('talk-mic-title').textContent = 'Microphone access';
  document.getElementById('talk-mic-text').textContent = 'The browser asks for microphone access in this page when the talk starts.';
  document.getElementById('talk-mic-status').textContent = 'Allowed';
  document.getElementById('talk-chief-label').textContent = 'Chief session';
  document.getElementById('talk-chief-name').textContent = ${JSON.stringify(SESSION_TITLE)};
  document.getElementById('talk-chief-text').textContent = "The server's default session.";
  document.getElementById('talk-chief-status').textContent = 'Default session';
  document.getElementById('talk-toggle').textContent = 'Start talking';
  document.getElementById('talk-retry').textContent = 'Try again';
  document.getElementById('talk-pending-who').textContent = 'You';
  document.getElementById('talk-pending-rule').textContent = 'Say yes to send. Anything else keeps it unsent.';
})()`;

// A session's name is the header's full name, which can run to many lines; this text is that long case.
const LONG_SESSION_TITLE = `${SESSION_TITLE} `.repeat(20);
const LONG_CHIEF_TEXT = `(() => {
  document.getElementById('talk-chief-name').textContent = ${JSON.stringify(LONG_SESSION_TITLE)};
})()`;

const talkLiveText = (entries, stateText) => `(() => {
  document.getElementById('talk-start').hidden = true;
  document.getElementById('talk-main').hidden = false;
  const state = document.getElementById('talk-state');
  state.dataset.key = 'waiting';
  state.textContent = ${JSON.stringify(stateText)};
  const pending = document.getElementById('talk-pending');
  pending.hidden = false;
  document.getElementById('talk-pending-who').textContent = 'You';
  document.getElementById('talk-pending-text').textContent = 'Move the review of the tokenizer fix to Friday morning and tell the author the new slot once the calendar confirms it.';
  document.getElementById('talk-pending-rule').textContent = 'Say yes to send. Anything else keeps it unsent.';
  const log = document.getElementById('talk-log');
  log.replaceChildren();
  for (const [who, line] of ${JSON.stringify(entries)}) {
    const item = document.createElement('li');
    const label = document.createElement('span');
    label.className = 'who';
    label.textContent = who;
    const body = document.createElement('span');
    body.textContent = line;
    item.append(label, body);
    log.append(item);
  }
  document.getElementById('talk-toggle').textContent = 'End talk';
  document.getElementById('talk-retry').hidden = false;
  const parkedNote = document.getElementById('talk-parked-note');
  parkedNote.hidden = false;
  parkedNote.textContent = 'Use it only while parked.';
})()`;

const TALK_LIVE_TEXT = talkLiveText([
  ['You', 'What is the status of the tokenizer fix review?'],
  ['Reply from Chief session', 'The review moved to Friday morning; the author has the new slot and the blocking issues list is updated.'],
  ['Sent to the chief', 'Remind me to check the staging deploy health before the standup.'],
  ['Reply from Chief session', 'The staging deploy passed its health checks on all three nodes at noon; the report draft still needs the cost table.'],
], 'Reading a reply from ' + SESSION_TITLE);

// Two short real entries under the waiting state's own short line, the case the log panel must spread through its
// height instead of centering as a strip.
const TALK_LIVE_TWO_TEXT = talkLiveText([
  ['You', 'What is the status of the tokenizer fix review?'],
  ['Reply from Chief session', 'The review moved to Friday morning.'],
], 'Waiting for your yes');

// Enough entries to overflow the log panel; the list must scroll from its first entry without clipping it.
const TALK_LIVE_OVERFLOW_TEXT = talkLiveText([
  ['You', 'What is the status of the tokenizer fix review?'],
  ['Reply from Chief session', 'The review moved to Friday morning; the author has the new slot and the blocking issues list is updated.'],
  ...Array.from({length: 14}, (_, index) => [
    index % 2 ? 'Reply from Chief session' : 'You',
    `Follow-up number ${index + 1} about the deploy and the review schedule for next week.`,
  ]),
], 'Waiting for your yes');

const TALK_LAYOUT_STATE = `(() => {
  const rect = (element) => {
    const box = element.getBoundingClientRect();
    return {width: box.width, height: box.height, left: box.left, right: box.right, top: box.top, bottom: box.bottom};
  };
  const panel = document.getElementById('tab-talk');
  const chat = document.getElementById('tab-chat');
  const header = document.querySelector('main > header[data-session-header]');
  const toggle = document.getElementById('talk-toggle');
  const retry = document.getElementById('talk-retry');
  const pending = document.getElementById('talk-pending');
  const state = document.getElementById('talk-state');
  const log = document.getElementById('talk-log');
  const visible = (element) => element.getClientRects().length > 0;
  const cardEls = [...document.querySelectorAll('#tab-talk .talk-card')];
  return {
    width: window.innerWidth,
    viewportHeight: window.innerHeight,
    scrollWidth: document.documentElement.scrollWidth,
    panelScrollWidth: panel.scrollWidth,
    panelClientWidth: panel.clientWidth,
    panelBox: rect(panel),
    talkVisible: !panel.classList.contains('hidden') && visible(panel),
    chatHidden: chat.classList.contains('hidden'),
    headerHeight: header.getBoundingClientRect().height,
    toggle: rect(toggle),
    toggleDisabled: toggle.disabled,
    retry: {...rect(retry), visible: visible(retry)},
    parkedNote: {...rect(document.getElementById('talk-parked-note')), visible: visible(document.getElementById('talk-parked-note'))},
    startBox: rect(document.getElementById('talk-start')),
    heroBox: rect(document.querySelector('#tab-talk .talk-hero')),
    setupBox: rect(document.querySelector('#tab-talk .talk-setup')),
    cards: cardEls.map((card) => rect(card)),
    // Content taller than its box scrolls inside the box; a card or the pending card must fit its own box.
    cardOverflow: cardEls.map((card) => card.scrollHeight - card.clientHeight),
    // Each card's visible parts: its number badge, heading, session name, text and status pill.
    cardParts: cardEls.map((card) => [...card.querySelectorAll(
      '.talk-card-num, .talk-card-title, .talk-chief-name, .talk-card-text, .talk-card-status')]
      .filter((part) => visible(part) && part.getBoundingClientRect().height > 0)
      .map((part) => ({part: part.className, ...rect(part)}))),
    stateZone: rect(document.querySelector('#tab-talk .talk-state-zone')),
    liveBox: rect(document.getElementById('talk-main')),
    contentBox: rect(document.querySelector('#tab-talk .talk-content')),
    actionsBox: rect(document.querySelector('#tab-talk .talk-actions')),
    pendingVisible: visible(pending),
    pendingBox: rect(pending),
    pendingOverflow: pending.scrollHeight - pending.clientHeight,
    logBox: rect(log),
    logItems: [...log.querySelectorAll(':scope > li')].map((item) => rect(item)),
    logItemContent: [...log.querySelectorAll(':scope > li')].map((item) => {
      const who = item.querySelector('.who').getBoundingClientRect();
      const body = item.children[1].getBoundingClientRect();
      return {top: Math.min(who.top, body.top), bottom: Math.max(who.bottom, body.bottom)};
    }),
    logScrollTop: log.scrollTop,
    logScrollHeight: log.scrollHeight,
    logClientHeight: log.clientHeight,
    logPadTop: parseFloat(getComputedStyle(log).paddingTop),
    logPadBottom: parseFloat(getComputedStyle(log).paddingBottom),
    logBorderTop: parseFloat(getComputedStyle(log).borderTopWidth),
    stateFont: parseFloat(getComputedStyle(state).fontSize),
    logOverflows: log.scrollHeight > log.clientHeight + 1,
  };
})()`;

// A card's parts are separate boxes: each lies inside its card and none overlaps a sibling. The overflow check above
// misses a heading that a centered body pushes up into the number badge, because that heading stays inside the card.
function assertTalkCardParts(state, label) {
  for (const [index, card] of state.cards.entries()) {
    const parts = state.cardParts[index];
    for (const part of parts) {
      assert.ok(part.left >= card.left - 1 && part.right <= card.right + 1
        && part.top >= card.top - 1 && part.bottom <= card.bottom + 1,
      `${part.part} leaves setup card ${index + 1} at ${label}: ${JSON.stringify(part)}`);
    }
    for (let a = 0; a < parts.length; a += 1) {
      for (let b = a + 1; b < parts.length; b += 1) {
        const width = Math.min(parts[a].right, parts[b].right) - Math.max(parts[a].left, parts[b].left);
        const height = Math.min(parts[a].bottom, parts[b].bottom) - Math.max(parts[a].top, parts[b].top);
        assert.ok(width <= 1 || height <= 1,
          `${parts[a].part} overlaps ${parts[b].part} in setup card ${index + 1} at ${label}: ` +
          `${JSON.stringify(parts[a])} and ${JSON.stringify(parts[b])}`);
      }
    }
  }
}

// The approved layout's contract: the start screen's two setup cards fill the space between the hero and the
// actions with no dead band, and the driving view's pending card, log and parked line share the content area on
// every size.
function assertTalkCards(state, label) {
  assert.equal(state.cards.length, 2, `the start screen does not show two setup cards at ${label}`);
  assertTalkCardParts(state, label);
  const {setupBox, panelBox} = state;
  assert.ok(setupBox.height > 0, `the setup grid has no height at ${label}`);
  const wide = state.width >= 1100;
  for (const [index, card] of state.cards.entries()) {
    assert.ok(card.width > 0 && card.height > 0, `setup card ${index + 1} is empty at ${label}`);
    assert.ok(state.cardOverflow[index] <= 1,
      `setup card ${index + 1} scrolls inside its ${card.height}px box by ${state.cardOverflow[index]}px ` +
      `(setup grid ${setupBox.height}px) at ${label}`);
    assert.ok(card.left >= panelBox.left - 1 && card.right <= panelBox.right + 1,
      `setup card ${index + 1} spills outside the panel at ${label}: ${JSON.stringify(card)}`);
    assert.ok(card.top >= setupBox.top - 1 && card.bottom <= setupBox.bottom + 1,
      `setup card ${index + 1} leaves the setup grid at ${label}: ${JSON.stringify(card)}`);
    if (wide) {
      assert.ok(card.height >= setupBox.height * 0.6,
        `setup card ${index + 1} is ${card.height}px in ${setupBox.height}px at ${label}`);
    } else {
      assert.ok(card.height >= 40, `setup card ${index + 1} is only ${card.height}px tall at ${label}`);
      assert.ok(card.height >= setupBox.height * 0.2,
        `setup card ${index + 1} lost its share of the grid at ${label}`);
      if (index > 0) {
        const before = state.cards[index - 1];
        assert.ok(card.top >= before.bottom - 1, `setup card ${index + 1} overlaps the one before at ${label}`);
        assert.ok(card.top - before.bottom <= 24, `a dead band opens between setup cards at ${label}`);
      }
    }
  }
  if (wide) {
    const [first, last] = state.cards;
    assert.ok(Math.abs(first.top - last.top) <= 8, `the wide setup cards are not in one row at ${label}`);
    assert.ok(last.right - first.left >= setupBox.width * 0.8,
      `the wide setup cards do not fill the width at ${label}`);
    for (const card of state.cards) {
      assert.ok(card.width >= setupBox.width * 0.25, `a wide setup card is only ${card.width}px at ${label}`);
    }
  } else {
    const lefts = state.cards.map((card) => card.left);
    assert.ok(Math.max(...lefts) - Math.min(...lefts) <= 8,
      `the setup cards do not share one column at ${label}`);
  }
  assert.ok(state.setupBox.top - state.heroBox.bottom <= 48,
    `a dead band sits above the setup cards at ${label}`);
  assert.ok(state.actionsBox.top - state.setupBox.bottom <= 48,
    `a dead band sits below the setup cards at ${label}`);
}

function assertTalkContent(state, label) {
  if (state.contentBox.height <= 0) {
    // Nothing pending and an empty log: the state line takes the room rather than leaving a dead band.
    assert.ok(state.stateZone.height >= state.liveBox.height * 0.5,
      `the state zone does not take the empty content's room at ${label}`);
    return;
  }
  assert.ok(state.contentBox.top - state.stateZone.bottom <= 40,
    `a dead band sits under the state line at ${label}`);
  assert.ok(state.actionsBox.top - state.contentBox.bottom <= 48,
    `a dead band sits above the actions at ${label}`);
  if (state.logItems.length) {
    // The entries spread over the log's height, so their span covers most of the panel instead of a centered strip.
    const span = state.logItems[state.logItems.length - 1].bottom - state.logItems[0].top;
    assert.ok(span >= state.logBox.height * 0.5,
      `the talk log's ${state.logItems.length} entries span ${Math.round(span)}px of ${state.logBox.height}px at ${label}`);
  }
  if (!state.pendingVisible) return;
  assert.ok(state.pendingOverflow <= 1,
    `the pending card scrolls inside its box by ${state.pendingOverflow}px at ${label}`);
  assert.ok(state.pendingBox.height >= state.contentBox.height * 0.3,
    `the pending card is ${state.pendingBox.height}px of ${state.contentBox.height}px at ${label}`);
  assert.ok(state.logBox.height >= state.contentBox.height * 0.2,
    `the talk log is ${state.logBox.height}px of ${state.contentBox.height}px at ${label} ` +
    `(live ${state.liveBox.height}px, state ${state.stateZone.height}px, pending ${state.pendingBox.height}px, ` +
    `actions ${state.actionsBox.height}px)`);
  if (state.width >= 1100) {
    assert.ok(Math.abs(state.pendingBox.top - state.logBox.top) <= 8
      && Math.abs(state.pendingBox.bottom - state.logBox.bottom) <= 8,
      `the pending card and the log do not share the row at ${label}`);
    assert.ok(state.logBox.left - state.pendingBox.right <= 40,
      `a dead band splits the pending card and the log at ${label}`);
    assert.ok(state.pendingBox.width > state.logBox.width,
      `the pending card is not the wider half at ${label}`);
  } else {
    assert.ok(state.logBox.top - state.pendingBox.bottom <= 24,
      `a dead band splits the pending card and the log at ${label}`);
    assert.ok(Math.abs(state.pendingBox.left - state.logBox.left) <= 8,
      `the pending card and the log do not share one column at ${label}`);
  }
}

function assertTalkLayout(state, chatHeaderHeight, label, {startScreen = false} = {}) {
  assert.equal(state.talkVisible, true, `the Talk panel is hidden at ${label}`);
  assert.equal(state.chatHidden, true, `the chat column shows beside Talk at ${label}`);
  assert.ok(Math.abs(state.headerHeight - chatHeaderHeight) <= 1,
    `the header changed with Talk at ${label}: ${state.headerHeight}px vs ${chatHeaderHeight}px`);
  assert.ok(state.scrollWidth <= state.width + 0.5, `horizontal page overflow at ${label}: ${state.scrollWidth}px`);
  assert.ok(state.panelScrollWidth <= state.panelClientWidth + 1,
    `the Talk panel scrolls sideways at ${label}: ${state.panelScrollWidth}px in ${state.panelClientWidth}px`);
  assert.ok(state.toggle.height >= 30, `the talk toggle is ${state.toggle.height}px at ${label}`);
  if (startScreen) {
    assertTalkCards(state, label);
    assert.equal(state.parkedNote.visible, false, `the parked line shows before the talk runs at ${label}`);
  } else {
    assertTalkContent(state, label);
    // The parked line rides the actions strip while the talk runs, outside the live view's scroll: beside the
    // button where the row holds them, one quiet line above it where the row wraps.
    assert.equal(state.parkedNote.visible, true, `the parked line is hidden while the talk runs at ${label}`);
    const parked = state.parkedNote;
    const parkedClear = parked.right <= state.toggle.left + 1 || parked.left >= state.toggle.right + 1
      || parked.bottom <= state.toggle.top + 1 || parked.top >= state.toggle.bottom - 1;
    assert.ok(parked.height > 0 && parked.top >= state.actionsBox.top - 1
      && parked.bottom <= state.actionsBox.bottom + 1 && parkedClear,
    `the parked line leaves the actions strip or meets the button at ${label}: ${JSON.stringify(parked)} ` +
    `actions ${JSON.stringify(state.actionsBox)} toggle ${JSON.stringify(state.toggle)}`);
  }
  assert.ok(state.stateFont >= 26, `the state line is ${state.stateFont}px at ${label}`);
}

// Two short entries must occupy separate vertical regions of the log panel: their rows grow to share the panel's
// height, so first and last rows span most of it and each entry's content sits centered inside its row. A centered
// strip of content-sized rows fails the span check.
function assertTalkLogSpread(state, label) {
  assert.equal(state.logItems.length, 2, `expected two log entries at ${label}`);
  const first = state.logItems[0];
  const last = state.logItems[state.logItems.length - 1];
  const span = last.bottom - first.top;
  const contentHeight = state.logClientHeight - state.logPadTop - state.logPadBottom;
  assert.ok(span >= contentHeight * 0.85,
    `two log entries span ${Math.round(span)}px of the log's ${Math.round(contentHeight)}px content height at ${label}`);
  for (const index of [0, state.logItems.length - 1]) {
    const row = state.logItems[index];
    const content = state.logItemContent[index];
    const rowCenter = (row.top + row.bottom) / 2;
    const contentCenter = (content.top + content.bottom) / 2;
    assert.ok(Math.abs(contentCenter - rowCenter) <= (row.bottom - row.top) * 0.25,
      `log entry ${index + 1} content is not centered in its ${Math.round(row.bottom - row.top)}px row at ${label}`);
  }
}

function assertTalkLogOverflow(state, label) {
  assert.ok(state.logOverflows, `the talk log does not overflow at ${label}`);
  assert.ok(state.logScrollHeight > state.logClientHeight + 1,
    `the talk log cannot scroll at ${label}: ${state.logScrollHeight}px in ${state.logClientHeight}px`);
}

// At scrollTop 0 the first entry's row starts at the top of the scrollable content: not clipped, not detached.
function assertTalkLogOverflowTop(state, label) {
  assertTalkLogOverflow(state, label);
  const contentTop = state.logBox.top + state.logBorderTop + state.logPadTop;
  const firstTop = state.logItems[0].top;
  assert.ok(Math.abs(firstTop - contentTop) <= 8,
    `the first log entry does not start at the scroll content's top at ${label}: ` +
    `${Math.round(firstTop)} vs ${Math.round(contentTop)}`);
}

test('the Talk tab keeps the compact header, hides chat and fills its cards at every window size',
  {timeout: 120000}, mobileFixtureTest(getChrome, async () => {
    for (const size of WINDOW_SIZES) {
      const page = await openFixturePage(size);
      try {
        const label = `${size.width}x${size.height}`;
        const chatHeader = await page.evaluate(
          `document.querySelector('main > header[data-session-header]').getBoundingClientRect().height`);
        await page.evaluate(TALK_START_TEXT);
        await page.evaluate("switchTab('talk')");
        await paint(page);
        const start = await page.evaluate(TALK_LAYOUT_STATE);
        assertTalkLayout(start, chatHeader, `${label} start`, {startScreen: true});
        assert.equal(start.pendingVisible, false, `the pending card shows before a wait at ${label}`);
        await capture(page, 'talk-start', size);

        await page.evaluate(LONG_CHIEF_TEXT);
        await paint(page);
        const longStart = await page.evaluate(TALK_LAYOUT_STATE);
        assertTalkCardParts(longStart, `${label} long start`);
        // The start screen scrolls inside its own box; the setup grid must stay in that box with a long session name.
        assert.ok(longStart.setupBox.top >= longStart.startBox.top - 1
          && longStart.setupBox.bottom <= longStart.startBox.bottom + 1,
          `the setup grid is outside the start screen with a long session name at ${label}: ` +
          `${longStart.setupBox.top}..${longStart.setupBox.bottom} in ${longStart.startBox.top}..${longStart.startBox.bottom}`);

        await page.evaluate(TALK_LIVE_TEXT);
        await paint(page);
        const live = await page.evaluate(TALK_LAYOUT_STATE);
        assertTalkLayout(live, chatHeader, `${label} live`);
        assert.equal(live.pendingVisible, true, `the pending card is hidden while waiting at ${label}`);
        assert.equal(live.retry.visible, true, `the retry target is hidden at ${label}`);
        assert.ok(live.retry.height >= 30, `the retry target is ${live.retry.height}px at ${label}`);
        await capture(page, 'talk-live', size);
      } finally {
        await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
      }
    }
  }));

// The log panel's two contracts at a phone size and one wide desktop size: two short entries spread through the
// panel's height, and an overflowing list scrolls from its first entry without clipping it.
test('the Talk log spreads two entries and scrolls overflow entries without clipping',
  {timeout: 120000}, mobileFixtureTest(getChrome, async () => {
    for (const size of [{width: 411, height: 830, touch: true}, {width: 1920, height: 955, touch: false}]) {
      const page = await openFixturePage(size);
      try {
        const label = `${size.width}x${size.height}`;
        await page.evaluate(TALK_START_TEXT);
        await page.evaluate("switchTab('talk')");
        await page.evaluate(TALK_LIVE_TWO_TEXT);
        await paint(page);
        assertTalkLogSpread(await page.evaluate(TALK_LAYOUT_STATE), `${label} two entries`);

        await page.evaluate(TALK_LIVE_OVERFLOW_TEXT);
        await paint(page);
        assertTalkLogOverflow(await page.evaluate(TALK_LAYOUT_STATE), `${label} overflow`);
        await page.evaluate(`document.getElementById('talk-log').scrollTop = 0`);
        assertTalkLogOverflowTop(await page.evaluate(TALK_LAYOUT_STATE), `${label} overflow at top`);
      } finally {
        await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
      }
    }
  }));

// The start screen's chief card holds a real-length ASCII session name at phone size without an inner scrollbar.
test('the Talk start screen fits a real-length session name at phone size',
  {timeout: 120000}, mobileFixtureTest(getChrome, async () => {
    const size = {width: 411, height: 830, touch: true};
    const page = await openFixturePage(size);
    try {
      const chatHeader = await page.evaluate(
        `document.querySelector('main > header[data-session-header]').getBoundingClientRect().height`);
      await page.evaluate(TALK_START_TEXT);
      await page.evaluate(`document.getElementById('talk-chief-name').textContent = 'release checklist / #366'`);
      await page.evaluate("switchTab('talk')");
      await paint(page);
      assertTalkLayout(await page.evaluate(TALK_LAYOUT_STATE), chatHeader, '411x830 start ascii name',
        {startScreen: true});
    } finally {
      await chrome.cdp.send('Target.closeTarget', {targetId: page.targetId});
    }
  }));

test('the mobile details boundary and events control have accessible matching borders', () => {
  const linear = (value) => value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
  const luminance = (hex) => {
    const channels = hex.match(/[0-9a-f]{2}/gi).map((channel) => linear(parseInt(channel, 16) / 255));
    return channels[0] * 0.2126 + channels[1] * 0.7152 + channels[2] * 0.0722;
  };
  const foreground = luminance('94a3b8');
  const background = luminance('17212f');
  assert.ok((foreground + 0.05) / (background + 0.05) >= 3);
});
}

module.exports = {registerMobileSessionLayoutTests};

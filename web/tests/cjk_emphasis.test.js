'use strict';
// The CJK emphasis rule (web/static/js/cjk-emphasis.js), registered by markdown-renderer.js on the marked build the
// page serves. The build is the vendored file index.html names, so these cases run on the page's own marked.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const { loadScripts } = require('./lib/static_sources');
const { buildRendererContext } = require('./renderer_vm_context');

const WEB_ROOT = path.join(__dirname, '..');
const INDEX_HTML = fs.readFileSync(path.join(WEB_ROOT, 'templates', 'index.html'), 'utf8');
const MARKED_TAG = /<script src="\/static\/vendor\/(marked-[^"]+\.min\.js)"><\/script>/;
const MARKED_SRC = fs.readFileSync(path.join(WEB_ROOT, 'static', 'vendor', INDEX_HTML.match(MARKED_TAG)[1]), 'utf8');

// The page's renderer context: the page's marked build, then math-scanner.js and markdown-renderer.js in page order.
// markdown-renderer.js loads cjk-emphasis.js first, through the loader's name mapping.
function loadPageRenderer() {
  const context = buildRendererContext();
  vm.createContext(context);
  vm.runInContext(MARKED_SRC, context, { filename: 'marked.min.js' });
  loadScripts(context, ['math-scanner.js', 'markdown-renderer.js']);
  return context;
}

// The same build with no repo renderer: marked's stock tokenizer and renderer.
function loadStockMarked() {
  const context = { console };
  vm.createContext(context);
  vm.runInContext(MARKED_SRC, context, { filename: 'marked.min.js' });
  return context.marked;
}

// One render the way the page renders a finished message.
function render(context, md) {
  return context.marked.parse(context.fixNestedFences(md)).trim();
}

// The same message with the rule switched off: the stock result the page showed before the rule.
function renderWithoutRule(context, md) {
  context.ENABLE_CJK_EMPHASIS = false;
  try {
    return render(context, md);
  } finally {
    context.ENABLE_CJK_EMPHASIS = true;
  }
}

// The first code block that a new vm context renders costs the page renderer tens of milliseconds; a later code block
// in that context costs under a millisecond. warmPageRenderer renders one at load, so that cost stays out of each
// test's time. The tests share this context and leave it as they found it: renderWithoutRule restores the switch, and
// the streaming tests reset streamPaintCodeTokens.
function warmPageRenderer(context) {
  render(context, '```\n**中文：**图\n```');
  return context;
}
const PAGE_RENDERER = warmPageRenderer(loadPageRenderer());

test('the four cases of the bug render bold and italic with no asterisk left', () => {
  const ctx = PAGE_RENDERER;
  assert.equal(render(ctx, '**Slack带图回复：**图片比文字晚'), '<p><strong>Slack带图回复：</strong>图片比文字晚</p>');
  assert.equal(render(ctx, '**运行中收到的消息：** 我给'), '<p><strong>运行中收到的消息：</strong> 我给</p>');
  assert.equal(render(ctx, '中文**“引号”**后'), '<p>中文<strong>“引号”</strong>后</p>');
  assert.equal(render(ctx, '**会话空白**：抽查'), '<p><strong>会话空白</strong>：抽查</p>');
});

test('CJK marks from U+3001 to U+303F beside Han or Latin characters render as bold and italic', () => {
  const ctx = PAGE_RENDERER;
  assert.equal(render(ctx, '中文**「词」**English'), '<p>中文<strong>「词」</strong>English</p>');
  assert.equal(render(ctx, '这是**重点。**English'), '<p>这是<strong>重点。</strong>English</p>');
  assert.equal(render(ctx, '**「标题」**2025'), '<p><strong>「标题」</strong>2025</p>');
  assert.equal(render(ctx, 'Python**《书名》**中文'), '<p>Python<strong>《书名》</strong>中文</p>');
  assert.equal(render(ctx, 'a*「斜」*b'), '<p>a<em>「斜」</em>b</p>');
  assert.equal(render(ctx, '中文**【注】**中文'), '<p>中文<strong>【注】</strong>中文</p>');
  assert.equal(render(ctx, '中文**、然后**中文'), '<p>中文<strong>、然后</strong>中文</p>');
  assert.equal(render(ctx, '中文**范围〜**中文'), '<p>中文<strong>范围〜</strong>中文</p>');
});

test('each full-width mark beside a Latin letter or a digit pairs as a reader expects', () => {
  const ctx = PAGE_RENDERER;
  assert.equal(render(ctx, 'Note**Go，**is'), '<p>Note<strong>Go，</strong>is</p>');
  assert.equal(render(ctx, 'Done**2025！**ok'), '<p>Done<strong>2025！</strong>ok</p>');
  assert.equal(render(ctx, 'Why**ok？**yes'), '<p>Why<strong>ok？</strong>yes</p>');
  assert.equal(render(ctx, 'Key**id：**value'), '<p>Key<strong>id：</strong>value</p>');
  assert.equal(render(ctx, 'Item**one；**two'), '<p>Item<strong>one；</strong>two</p>');
  assert.equal(render(ctx, 'Call（**f**now'), '<p>Call（<strong>f</strong>now</p>');
  assert.equal(render(ctx, 'Call**f**）now'), '<p>Call<strong>f</strong>）now</p>');
});

test('the ideographic space U+3000 is whitespace, so a run beside it keeps the stock result', () => {
  const ctx = PAGE_RENDERER;
  const md = '中文**\u3000强调**中文';
  assert.equal(render(ctx, md), renderWithoutRule(ctx, md));
});

test('a list item that starts with bold text ending in a full-width colon renders bold', () => {
  const ctx = PAGE_RENDERER;
  assert.equal(render(ctx, '- **注意：**这里'), '<ul>\n<li><strong>注意：</strong>这里</li>\n</ul>');
});

test('* and *** next to full-width punctuation open and close as italic and bold-italic', () => {
  const ctx = PAGE_RENDERER;
  assert.equal(render(ctx, '*强调：*图'), '<p><em>强调：</em>图</p>');
  assert.equal(render(ctx, '***强调：***图'), '<p><em><strong>强调：</strong></em>图</p>');
  assert.equal(render(ctx, '***中文：**图'), '<p>*<strong>中文：</strong>图</p>');
});

test('Han characters beside the delimiters, with and without punctuation, pair as a reader expects', () => {
  const ctx = PAGE_RENDERER;
  assert.equal(render(ctx, '中文**中文**中文'), '<p>中文<strong>中文</strong>中文</p>');
  assert.equal(render(ctx, '中文*强调*中文'), '<p>中文<em>强调</em>中文</p>');
  assert.equal(render(ctx, '这是**“强调”**的'), '<p>这是<strong>“强调”</strong>的</p>');
  assert.equal(render(ctx, '中文**（注）**中文'), '<p>中文<strong>（注）</strong>中文</p>');
  assert.equal(render(ctx, '中文**，然后**中文'), '<p>中文<strong>，然后</strong>中文</p>');
  assert.equal(render(ctx, '中文**「词」**中文'), '<p>中文<strong>「词」</strong>中文</p>');
  assert.equal(render(ctx, '这是**重点！**真的'), '<p>这是<strong>重点！</strong>真的</p>');
  assert.equal(render(ctx, '**重点？**真的'), '<p><strong>重点？</strong>真的</p>');
});

test('Japanese and Korean neighbours follow the same rule', () => {
  const ctx = PAGE_RENDERER;
  assert.equal(render(ctx, 'これは**重要：**です'), '<p>これは<strong>重要：</strong>です</p>');
  assert.equal(render(ctx, '**강조：**입니다'), '<p><strong>강조：</strong>입니다</p>');
});

test('the switch off restores marked\'s stock result for a CJK span', () => {
  const ctx = PAGE_RENDERER;
  assert.equal(renderWithoutRule(ctx, '**Slack带图回复：**图片比文字晚'), '<p>**Slack带图回复：**图片比文字晚</p>');
});

test('English inputs render byte for byte as marked does without the rule', () => {
  const ctx = PAGE_RENDERER;
  const stock = loadStockMarked();
  const english = [
    '2 * 3 * 4',
    'a**b',
    '**unclosed',
    '**bold** text and *italic* text',
    'a*b*c',
    '*a*',
    '***x***',
    'snake_case_name and __dunder__',
    'a * b * c',
    '5 ** 2 = 25',
  ];
  for (const md of english) {
    const withRule = render(ctx, md);
    assert.equal(withRule, renderWithoutRule(ctx, md), `the rule changed English input ${JSON.stringify(md)}`);
    assert.equal(withRule, stock.parse(md).trim(), `the page renders English input ${JSON.stringify(md)} unlike marked`);
  }
});

test('underscore runs, code, links and math render the same with the rule on and off', () => {
  const ctx = PAGE_RENDERER;
  const unchanged = [
    '__中文：__图',
    '_中文：_图',
    '中文 `**code**` 中文',
    '```\n**中文：**图\n```',
    '中文[链接](http://x.test/路径**中文：**)',
    '行内 $x**中文：**y$ 结束',
    '\\*中文：\\*图',
  ];
  for (const md of unchanged) {
    assert.equal(render(ctx, md), renderWithoutRule(ctx, md), `the rule changed ${JSON.stringify(md)}`);
  }
});

test('the streaming draft fed in pieces ends as the one-time render', () => {
  const ctx = PAGE_RENDERER;
  const line = '**Slack带图回复：**图片比文字晚\n\n- **注意：**这里\n\n中文**“引号”**后';
  ctx.streamPaintCodeTokens = [];
  let draft = '';
  for (const piece of [...line]) {
    draft += piece;
    ctx.parseStreamDraft(ctx.fixNestedFences(draft));
  }
  const streamed = ctx.parseStreamDraft(ctx.fixNestedFences(line));
  ctx.streamPaintCodeTokens = null;
  assert.equal(streamed.trim(), render(ctx, line));
});

test('the streaming draft shows bold as soon as the closing ** arrives', () => {
  const ctx = PAGE_RENDERER;
  ctx.streamPaintCodeTokens = [];
  const html = ctx.parseStreamDraft(ctx.fixNestedFences('**Slack带图回复：**图'));
  ctx.streamPaintCodeTokens = null;
  assert.match(html, /<strong>Slack带图回复：<\/strong>图/);
});

// ---------------------------------------------------------------------------
// The icon rule's repository scan (plan 4.2, the long-term rule). Each icon a CharlieBot page shows is drawn by
// the icon module from web/static/icons/icons.json and the Lucide files it names. The scan is in
// icon_rule_scan.js; this file holds the scan test and the exception list.
//
// This is a source-scan suite, not a unit suite: the scan reads every scanned source with several passes, and that does
// not fit the 0.15 s unit-time gate (dev/check-unit-test-time.mjs). The "Source scan tests" step of
// .github/workflows/ci.yml runs it on every pull request, outside that gate.
// ---------------------------------------------------------------------------
'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');

const { scanIconUses, failure, GUIDE } = require('./icon_rule_scan.js');

// The scanned tree: the repository root, whether the test runs from web/ or the repository root.
const ROOT = path.join(__dirname, '..', '..');

// The reasons an excused line is not an icon.
const MODULE_REASON = 'the icon module: the code that draws its icons, and its tests';
const DIAGRAM_REASON = 'a data diagram in a prompt template: a chart of frames, not an icon';
const CHART_REASON = 'the concurrency chart\'s SVG: a data chart, not an icon';
const FIGURE_REASON = 'the artifact chart figure\'s SVG: a data chart, not an icon';
const FIXTURE_REASON = 'an artifact check fixture: the SVG or flow text the check reads';
const TAG_FIXTURE_REASON = 'tag-structure test data: markup whose tags the check pairs, not an icon';
const COLD_READ_FIXTURE_REASON = 'cold-read sanitizer test data: markup the sanitizer reads, not an icon';
const PROVIDER_WARNING_REASON = 'Warning text read from provider responses or used in refusal tests';
const CHAT_TEXT_REASON = '▸ or ↳ text that a chat message carries: text sent to the chat, not drawn as an icon';
const TIMES_REASON = 'a count written as ×N in text';
const BREADCRUMB_REASON = 'the › between a comment heading and its question: text, not an icon';
const REACTION_REASON = 'a chat platform\'s reaction emoji or its test fixture: the platform\'s own reaction';
const TEST_DATA_REASON = 'test data for text escaping: the character under test, not an icon';
const PROSE_REASON = 'an ellipsis or arrow inside a sentence or a label: text, not an icon';
const HEADING_FIXTURE_REASON = 'page heading test data: an SVG title the heading code must skip, not an icon';
const TAB_TITLE_REASON = 'the ✓ before a tab\'s title: a title holds text only';
const ALERT_POST_REASON = 'the ⚠ that starts an alert post read from a chat channel: matched text, not drawn as an icon';
const TELEGRAM_ALERT_REASON = 'a cron load-failure alert sent to Telegram: notification text, not drawn as an icon';

function byFile(file, rows) {
  return rows.map(([text, reason]) => ({ file, text, reason }));
}

// Each exception excuses one line: the file, the exact text the line contains, and the reason. A finding is excused
// only when its file and its line both match an entry, so a new icon-like line in a listed file still fails.
const EXCEPTIONS = [
  ...byFile('rust/crates/features/chat_threads/src/platforms/slack/job_notices/post.rs', [
    ['head.starts_with(\'⚠\')', ALERT_POST_REASON],
  ]),
  ...byFile('web/templates/index.html', [
    ['id="model-switch-arrow">→</span>', PROSE_REASON],
    ['<div><b id="model-switch-panel-old"></b> → <b id="model-switch-', PROSE_REASON],
  ]),
  ...byFile('web/static/js/sidebar/session-move.js', [
    ['const MOVING_LABEL = \'Moving…\';', PROSE_REASON],
    ['dialog.status.textContent = move ? `Moving under ${move.label}…` : \'\';', PROSE_REASON],
  ]),
  ...byFile('web/static/js/chat/model-switch.js', [
    ["'Model switched: ' + from + ' → ' + to", PROSE_REASON],
  ]),
  ...byFile('web/features/artifacts/static/artifact-comments-notice.js', [
    ['var TITLE_MARK = \'✓ \';', TAB_TITLE_REASON],
  ]),
  ...byFile('prompts/debug_template.html', [
    ['<svg viewBox="0 0 930 110" xmlns="http://www.w3.org/2000/svg" role', DIAGRAM_REASON],
    ['refY="4.5" orient="auto"><path d="M0,0 L9,4.5 L0,9 z" fill="#5b677', DIAGRAM_REASON],
    ['<rect x="10" y="22" width="190" height="64" rx="8" fill="#ffffff" ', DIAGRAM_REASON],
    ['<line x1="202" y1="54" x2="250" y2="54" stroke="#5b6774" stroke-wi', DIAGRAM_REASON],
    ['<rect x="254" y="22" width="224" height="64" rx="8" fill="#ffffff"', DIAGRAM_REASON],
    ['<line x1="480" y1="54" x2="528" y2="54" stroke="#5b6774" stroke-wi', DIAGRAM_REASON],
    ['<rect x="532" y="22" width="180" height="64" rx="8" fill="#ffffff"', DIAGRAM_REASON],
    ['<line x1="714" y1="54" x2="762" y2="54" stroke="#5b6774" stroke-wi', DIAGRAM_REASON],
    ['<rect x="766" y="22" width="154" height="64" rx="8" fill="#ffffff"', DIAGRAM_REASON],
  ]),
  ...byFile('prompts/explain_template.html', [
    ['s multiply: 4 row counts × 7 radius bands × 3 offset groups = 84 f', PROSE_REASON],
    ['<svg viewBox="0 0 900 100" width="100%" role="img" aria-label="Fra', DIAGRAM_REASON],
    ['<rect x="10" y="20" width="230" height="60" rx="7" fill="#eef1f5" ', DIAGRAM_REASON],
    ['<line x1="240" y1="50" x2="290" y2="50" stroke="#5b6774"/>', DIAGRAM_REASON],
    ['<rect x="290" y="20" width="250" height="60" rx="7" fill="#eaf5ec"', DIAGRAM_REASON],
    ['<line x1="540" y1="50" x2="590" y2="50" stroke="#5b6774"/>', DIAGRAM_REASON],
    ['<rect x="590" y="20" width="300" height="60" rx="7" fill="#ffffff"', DIAGRAM_REASON],
    ['<svg viewBox="0 0 900 100" width="100%" role="img" aria-label="Pat', DIAGRAM_REASON],
    ['<rect x="10" y="20" width="160" height="60" rx="7" fill="#eef1f5" ', DIAGRAM_REASON],
    ['<line x1="170" y1="50" x2="200" y2="50" stroke="#5b6774"/>', DIAGRAM_REASON],
    ['<rect x="200" y="20" width="170" height="60" rx="7" fill="#ffffff"', DIAGRAM_REASON],
    ['<line x1="370" y1="50" x2="400" y2="50" stroke="#5b6774"/>', DIAGRAM_REASON],
    ['<rect x="400" y="20" width="170" height="60" rx="7" fill="#ffffff"', DIAGRAM_REASON],
    ['<line x1="570" y1="50" x2="600" y2="50" stroke="#5b6774"/>', DIAGRAM_REASON],
    ['<rect x="600" y="20" width="170" height="60" rx="7" fill="#eaf5ec"', DIAGRAM_REASON],
  ]),
  ...byFile('prompts/plan_template.html', [
    ['<svg class="wide" viewBox="0 0 960 120" role="img" aria-label="T', DIAGRAM_REASON],
    ['<defs><marker id="pl-ah-w" viewBox="0 0 8 8" refX="7" refY="4" m', DIAGRAM_REASON],
    ['<rect x="0" y="22" width="270" height="76" rx="8" fill="#eef1f5"', DIAGRAM_REASON],
    ['<line x1="280" y1="60" x2="335" y2="60" stroke="#5b6774" stroke-', DIAGRAM_REASON],
    ['<rect x="345" y="22" width="270" height="76" rx="8" fill="#fffff', DIAGRAM_REASON],
    ['<line x1="625" y1="60" x2="680" y2="60" stroke="#5b6774" stroke-', DIAGRAM_REASON],
    ['<rect x="690" y="22" width="270" height="76" rx="8" fill="#eef1f', DIAGRAM_REASON],
    ['<svg class="narrow" viewBox="0 0 334 246" role="img" aria-label=', DIAGRAM_REASON],
    ['<defs><marker id="pl-ah-n" viewBox="0 0 8 8" refX="7" refY="4" m', DIAGRAM_REASON],
    ['<rect x="17" y="0" width="300" height="56" rx="8" fill="#eef1f5"', DIAGRAM_REASON],
    ['<line x1="167" y1="56" x2="167" y2="92" stroke="#5b6774" stroke-', DIAGRAM_REASON],
    ['<rect x="17" y="94" width="300" height="56" rx="8" fill="#ffffff', DIAGRAM_REASON],
    ['<line x1="167" y1="150" x2="167" y2="186" stroke="#5b6774" strok', DIAGRAM_REASON],
    ['<rect x="17" y="188" width="300" height="56" rx="8" fill="#eef1f', DIAGRAM_REASON],
  ]),
  ...byFile('prompts/sitrep_template.html', [
    ['<svg class="wide" viewBox="0 0 960 200" role="img" aria-label="L', DIAGRAM_REASON],
    ['<defs><marker id="sr-ah-w" viewBox="0 0 8 8" refX="7" refY="4" m', DIAGRAM_REASON],
    ['<rect x="0" y="30" width="250" height="62" rx="8" fill="#f4f6f9"', DIAGRAM_REASON],
    ['<line x1="256" y1="61" x2="290" y2="61" stroke="#5b6774" stroke-', DIAGRAM_REASON],
    ['<rect x="296" y="30" width="300" height="62" rx="8" fill="#fdf1f', DIAGRAM_REASON],
    ['<line x1="602" y1="61" x2="636" y2="61" stroke="#5b6774" stroke-', DIAGRAM_REASON],
    ['<rect x="642" y="30" width="318" height="62" rx="8" fill="#f4f6f', DIAGRAM_REASON],
    ['<rect x="0" y="128" width="250" height="62" rx="8" fill="#f4f6f9', DIAGRAM_REASON],
    ['<line x1="256" y1="159" x2="290" y2="159" stroke="#5b6774" strok', DIAGRAM_REASON],
    ['<rect x="296" y="128" width="300" height="62" rx="8" fill="#e3ef', DIAGRAM_REASON],
    ['<line x1="602" y1="159" x2="636" y2="159" stroke="#5b6774" strok', DIAGRAM_REASON],
    ['<rect x="642" y="128" width="318" height="62" rx="8" fill="#e3ef', DIAGRAM_REASON],
    ['<svg class="narrow" viewBox="0 0 334 466" role="img" aria-label=', DIAGRAM_REASON],
    ['<defs><marker id="sr-ah-n" viewBox="0 0 8 8" refX="7" refY="4" m', DIAGRAM_REASON],
    ['<rect x="17" y="24" width="300" height="46" rx="8" fill="#f4f6f9', DIAGRAM_REASON],
    ['<line x1="167" y1="72" x2="167" y2="92" stroke="#5b6774" stroke-', DIAGRAM_REASON],
    ['<rect x="17" y="94" width="300" height="58" rx="8" fill="#fdf1f2', DIAGRAM_REASON],
    ['<line x1="167" y1="154" x2="167" y2="174" stroke="#5b6774" strok', DIAGRAM_REASON],
    ['<rect x="17" y="176" width="300" height="46" rx="8" fill="#f4f6f', DIAGRAM_REASON],
    ['<rect x="17" y="260" width="300" height="46" rx="8" fill="#f4f6f', DIAGRAM_REASON],
    ['<line x1="167" y1="308" x2="167" y2="328" stroke="#5b6774" strok', DIAGRAM_REASON],
    ['<rect x="17" y="330" width="300" height="58" rx="8" fill="#e3eff', DIAGRAM_REASON],
    ['<line x1="167" y1="390" x2="167" y2="410" stroke="#5b6774" strok', DIAGRAM_REASON],
    ['<rect x="17" y="412" width="300" height="46" rx="8" fill="#e3eff', DIAGRAM_REASON],
    ['<svg class="wide" viewBox="0 0 960 150" role="img" aria-label="F', DIAGRAM_REASON],
    ['<line x1="150" y1="34" x2="150" y2="138" stroke="#8c96a3"/>', DIAGRAM_REASON],
    ['<rect x="150" y="42" width="640" height="26" rx="5" fill="#8c96a', DIAGRAM_REASON],
    ['<rect x="150" y="102" width="21" height="26" rx="5" fill="#1163c', DIAGRAM_REASON],
    ['<svg class="narrow" viewBox="0 0 334 130" role="img" aria-label=', DIAGRAM_REASON],
    ['<rect x="0" y="46" width="300" height="20" rx="4" fill="#8c96a3"', DIAGRAM_REASON],
    ['<rect x="0" y="102" width="10" height="20" rx="4" fill="#1163c0"', DIAGRAM_REASON],
  ]),
  ...byFile('rust/crates/app/mock-home/src/bubble_and_pending.rs', [
    ['1. \\u{25b8} Rollout section', CHAT_TEXT_REASON],
    ['   \\u{21b3} Keep the batch size', CHAT_TEXT_REASON],
    ['2. \\u{25b8} Retry policy', CHAT_TEXT_REASON],
    ['   \\u{21b3} Cap the doubling', CHAT_TEXT_REASON],
    ['3. \\u{25b8} Summary', CHAT_TEXT_REASON],
    ['   \\u{21b3} Add the batch index', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/features/artifacts/src/fork_resolved_shape.rs', [
    ['let question = question.trim().trim_end_matches(\'→\').trim();', PROSE_REASON],
    ['<li>Which option? → 「keep」. Based on T843.', FIXTURE_REASON],
    ['<li>Which? → 「keep」. T843.', FIXTURE_REASON],
    ['<li>Which? → 「keep」.</li></ul></details>"#', FIXTURE_REASON],
    ['<li>Which store? → 「A」. T843 settles it.', FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/features/artifacts/src/chart_html.rs', [
    ['format!("<path d=\\"{d}\\" fill=', FIGURE_REASON],
    ['"<rect x=\\"{:.2}\\" y=\\"0\\"', FIGURE_REASON],
    ['<svg viewBox=\\"0 0 100 100\\" preserveAspectRatio=', FIGURE_REASON],
  ]),
  ...byFile('rust/crates/features/artifacts/src/cli/wrap.rs', [
    ['<p><svg viewBox=\\"0 0 900 90\\"><text>a</text></svg></p>', FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/features/artifacts/src/figure_scroll.rs', [
    ['an <svg> has no </svg>', PROSE_REASON],
    ['<p><svg viewBox=\\"0 0 930 110\\"', FIXTURE_REASON],
    ['<svg viewBox=\\"0 0\\n300 90\\">', FIXTURE_REASON],
    ['<figure><svg class=\\"wide\\"', FIXTURE_REASON],
    ['<svg class=\\"narrow\\" viewBox=', FIXTURE_REASON],
    ['<svg viewBox=\\"0 0 200 20\\">', FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/infra/html/src/tag_balance.rs', [
    ['assert_eq!(fault("<svg><rect x=\\"1\\"/><g><path/></g></svg><s', TAG_FIXTURE_REASON],
    ['"<template><div></section></template><!-- </div> --><svg><![', TAG_FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/features/artifacts/src/claim_labels_tests.rs', [
    ['<figure><svg><text>a</text></svg>', FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/features/artifacts/src/artifact_check.rs', [
    ['let sentence = QUOTE.replace_all(sentence, "「…」").into_owned();', PROSE_REASON],
    ['r</span><span class="ar">→</span><span class="b">frame</span></div', FIXTURE_REASON],
    ['"<div class=\\"demo\\"><svg viewBox=\\"0 0 10 10\\"><rect x=\\"0\\" y=\\"', FIXTURE_REASON],
    ['r#"<svg viewBox="0 0 100 40"><rect x="0" y="0" width="30" height="', FIXTURE_REASON],
    ['r#"<line x1="30" y1="15" x2="60" y2="15"/><text x="62" y="20">guar', FIXTURE_REASON],
    ['r#"<svg viewBox="0 0 10 10"></svg>"#,', FIXTURE_REASON],
    ['r#"<svg viewBox="0 0 10 10"><rect x="0" y="0" width="5" height="5"', FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/app/cli/src/commands/delegate_page_pictures.rs', [
    ['write("drawing.html", "<svg></svg>")', 'a verify fixture for a page with only an inline drawing'],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/cold_read.rs', [
    ['<body><svg viewBox="0 0 10 10"><rect', COLD_READ_FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/cold_read_trim.rs', [
    ['let rect = r#"<rect', COLD_READ_FIXTURE_REASON],
    ['r#"<svg viewBox="0 0 10 10"><title>Flow</title>{rect}', COLD_READ_FIXTURE_REASON],
    ['r#"<svg viewBox="0 0 10 10"><title>Flow</title><!--[{} B svg omitted]-->', COLD_READ_FIXTURE_REASON],
    ['let circle = r#"<circle', COLD_READ_FIXTURE_REASON],
    ['r#"<svg><foreignObject>', COLD_READ_FIXTURE_REASON],
    ['let page = format!("<svg>{path}</svg>");', COLD_READ_FIXTURE_REASON],
    ['format!("<svg><!--[{} B svg omitted]--></svg>"', COLD_READ_FIXTURE_REASON],
    ['let page = r#"<svg data-note=', COLD_READ_FIXTURE_REASON],
    ['let geometry = r#"<rect', COLD_READ_FIXTURE_REASON],
    ['<svg data-note="a > b"><text data-note="</svg>">图表</text>', COLD_READ_FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/plan_close_check.rs', [
    ['<script>var x=1;</script><svg><text>diagram</text></svg>', COLD_READ_FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/cold_read_probe_failure.rs', [
    ['answer.strip_prefix("⚠️")', PROVIDER_WARNING_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/cold_read_probe_tests.rs', [
    ['"⚠ Individual quota reached. Please upgrade', PROVIDER_WARNING_REASON],
  ]),
  ...byFile('rust/crates/backends/all/src/drivers/antigravity/acp.rs', [
    ["trimmed.starts_with('⚠')", PROVIDER_WARNING_REASON],
    ['⚠ Your AI credits balance is too low to continue.', PROVIDER_WARNING_REASON],
    ['"⚠ remember to water the plants"', PROVIDER_WARNING_REASON],
  ]),
  ...byFile('rust/crates/backends/all/src/drivers/antigravity/antigravity_cli.rs', [
    ['"⚠ 5-hour third-party usage limit reached.', PROVIDER_WARNING_REASON],
    ['⚠ Your AI credits balance is too low to continue.', PROVIDER_WARNING_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/backend_retry.rs', [
    ['is_quota_end("⚠ Your AI credits balance is too low to continue."', PROVIDER_WARNING_REASON],
  ]),
  ...byFile('rust/crates/runtime/agents/src/provider_refusal.rs', [
    ['⚠ Your AI credits balance is too low to continue.', PROVIDER_WARNING_REASON],
    ['⚠️ Your AI credits balance is too low to continue.', PROVIDER_WARNING_REASON],
    ['answer.strip_prefix("⚠️")', PROVIDER_WARNING_REASON],
    ['bare_answer_refusal("⚠️ your account has been banned")', PROVIDER_WARNING_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/cold_read_opening_terms.rs', [
    ['const ELLIPSES: [&str; 2] = ["…", "..."];', PROSE_REASON],
    ['let visible = "「先做…后看」是页面的话";', PROSE_REASON],
    ['assert_eq!(decided(visible, &[], &["先做"]).0, ["先做…后看"]);', PROSE_REASON],
  ]),
  ...byFile('rust/crates/features/failure_triage/src/example.rs', [
    ['const OMITTED: char = \'…\';', PROSE_REASON],
    ['let tail = if text[end..].trim().is_empty() { "" } else { "…" };', PROSE_REASON],
    ['let lead = if start > 0 { "…" } else { "" };', PROSE_REASON],
  ]),
  ...byFile('rust/crates/features/failure_triage/src/example_tests.rs', [
    ['[(format!("preamble\\n{line}\\nmore"), "…error: é")', PROSE_REASON],
  ]),
  ...byFile('rust/crates/features/artifacts/src/artifact_view.rs', [
    ['"计划😀",', TEST_DATA_REASON],
    ['ns(r#"window.__cbcServerSessionId="\\u8ba1\\u5212\\ud83d\\ude00";"#));', TEST_DATA_REASON],
  ]),
  ...byFile('rust/crates/features/cron/src/alert.rs', [
    ['format!("⚠️ cron tasks failed to load: {}"', TELEGRAM_ALERT_REASON],
    ['assert_eq!(*notifications.lock().unwrap(), ["⚠️ cron tasks failed to load: alpha, beta".to_string()]);', TELEGRAM_ALERT_REASON],
    ['"⚠️ cron tasks failed to load: alpha, beta".to_string(),', TELEGRAM_ALERT_REASON],
    ['"⚠️ cron tasks failed to load: beta, gamma".to_string(),', TELEGRAM_ALERT_REASON],
    ['"⚠️ cron tasks failed to load: alpha, beta".to_string(),', TELEGRAM_ALERT_REASON],
  ]),
  ...byFile('rust/crates/features/chat_threads/src/platforms/discord/discord_client/tests.rs', [
    ['222222222222222222", "\\u{1F440}")', REACTION_REASON],
    ['222222222222222222", "\\u{1F440}")', REACTION_REASON],
  ]),
  ...byFile('rust/crates/features/chat_threads/src/platforms/discord/discord_listener.rs', [
    ['const ACK_EMOJI: &str = "👀";', REACTION_REASON],
  ]),
  ...byFile('rust/crates/features/chat_threads/src/platforms/slack/auto_reply/passages.rs', [
    ['const GAP: &str = "[…]";', PROSE_REASON],
  ]),
  ...byFile('rust/crates/features/usage/src/calendar.rs', [
    ['Ok(format!("{} → {}", self.monday, last_day))', PROSE_REASON],
    ['t.label().expect("the label formats"), "2026-10-19 → 2026-10-25");', PROSE_REASON],
  ]),
  ...byFile('rust/crates/features/usage/src/page_memo.rs', [
    ['week: "2026-11-02 → 2026-11-08".to_string(),', PROSE_REASON],
  ]),
  ...byFile('rust/crates/features/english/src/input.rs', [
    ['let marker = if diff {', CHAT_TEXT_REASON],
    ['entry.split_once("\\n   ↳ ")', CHAT_TEXT_REASON],
    ['answer.strip_prefix("Reply\\n   ↳ ")', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/features/english/src/tests.rs', [
    ['let diff = "[Diff comments', CHAT_TEXT_REASON],
    ['let picks = "[Artifact comments', CHAT_TEXT_REASON],
    ['let click = "[Status', CHAT_TEXT_REASON],
    ['2. ▸ A long quote', CHAT_TEXT_REASON],
    ['2. ▸ \\"Page size\\"', CHAT_TEXT_REASON],
    ['{click}Update', CHAT_TEXT_REASON],
    ['{click}Reply', CHAT_TEXT_REASON],
  ]),
  ...byFile('web/static/js/chat/attachments.js', [
    ['const STATUS_CLICK = new RegExp(', CHAT_TEXT_REASON],
    ["+ '(\\n   ↳ ", CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/features/github/src/verdict_words_tests.rs', [
    ['1. ▸ Q1\\n   ↳ approve with the comment', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/features/taste/src/lib.rs', [
    ['"This should not be a question → Deploy config change"', PROSE_REASON],
    ['▸ Q1: Which rollout action?', CHAT_TEXT_REASON],
    ['↳ {PICK_ANSWER}', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/features/usage/src/page_rows.rs', [
    ['format!("{first} → {last}")', PROSE_REASON],
  ]),
  ...byFile('rust/crates/features/usage/src/page_tests.rs', [
    ['xt["ctx"]["rows"][0]["window"], json!("2026-02-01 → 2026-02-09"));', PROSE_REASON],
    ['{start} &rarr;</span> <span class=\\"ts\\">{end}</span>', PROSE_REASON],
  ]),
  ...byFile('rust/crates/features/web_reply/src/reply.rs', [
    ['"1. ▸ \\"Keep the phone status toggle sticky while scrolling\\"\\n",', CHAT_TEXT_REASON],
    ['"   ↳ 这一条为什么要改？先说明理由再动手。"', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/cold_read_not_shown.rs', [
    ['[-*•▸↳]', CHAT_TEXT_REASON],
    ['1. ▸ The cache is full', CHAT_TEXT_REASON],
    ['↳ Then restart it', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/infra/core/src/page_answer_message.rs', [
    ['line.split_once(". ▸ ")', CHAT_TEXT_REASON],
    ['line.strip_prefix("   ↳ ")', CHAT_TEXT_REASON],
    ['/a] (1)\\n\\n1. ▸ Q1\\n   ↳ one', CHAT_TEXT_REASON],
    ['/b] (1)\\n\\n1. ▸ Q1\\n   ↳ two', CHAT_TEXT_REASON],
    ['tmp/p.html] (2)\\n\\n1. ▸ Q1\\n   ↳ a', CHAT_TEXT_REASON],
    ['/p] (3)\\n\\n1. ▸ Q1\\n   ↳ Keep it', CHAT_TEXT_REASON],
    ['2. ▸ Q2 \\"head\\"\\n   \\"quoted\\n   ↳ first', CHAT_TEXT_REASON],
    ['entry("Section › Q3", "c"),', BREADCRUMB_REASON],
  ]),
  ...byFile('rust/crates/features/chat_threads/src/platforms/slack/asked_tests.rs', [
    ['1. ▸ Draft\\n   ↳ send it', CHAT_TEXT_REASON],
    ['1. ▸ Waiting on you · session {session} · item {item}', CHAT_TEXT_REASON],
    ['   ↳ Reply\\n   ↳ send it', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/features/artifacts/src/page_answers_tests.rs', [
    ['content.push_str(&format!("\\n{}. ▸ {question}\\n   ↳ {answer}", index + 1));', CHAT_TEXT_REASON],
    ['("Heading › Q1 \\"x\\"", "a comment")', BREADCRUMB_REASON],
  ]),
  ...byFile('rust/crates/features/taste/src/line_answers.rs', [
    ['1. ▸ Q9\\n   ↳ none', CHAT_TEXT_REASON],
    ['1. ▸ Q1\\n   ↳ stdout\\n\\n2. ▸ Q2', CHAT_TEXT_REASON],
    ['1. ▸ Q2\\n   ↳ regional', CHAT_TEXT_REASON],
    ['1. ▸ Q1\\n   ↳ x', CHAT_TEXT_REASON],
    ['1. ▸ Q2\\n   ↳ agent', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/features/web_reply/src/status/tests.rs', [
    ['us · Waiting on you]\\n1. ▸ Waiting on you · session {session_id} ·', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/features/web_reply/src/status/tests/item_ids.rs', [
    ['1. ▸ Waiting on you · session {session_id} · item {item_id} · since {since}\\n   ↳ Reply"', CHAT_TEXT_REASON],
    ['let arrow = if index == 0 { "↳ " } else { "" };', CHAT_TEXT_REASON],
    ['"▸ ↳ Done\\n1. ▸ Waiting on you · session {sid} · item {other_id} · since {other_since}\\n↳ Done\\nDone"', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/infra/compat/src/jinja.rs', [
    ['"caf\\u{e9} \\u{2014} \\u{4e2d}\\u{6587} \\u{1f600}",', TEST_DATA_REASON],
    ['"\\u{4e2d}<a href=\\"x\\">&\'\\u{1f600}\\\\', TEST_DATA_REASON],
  ]),
  ...byFile('rust/crates/infra/compat/src/json_bytes.rs', [
    ['utf16le_with_bom("{\\"a\\":\\"\\u{1F600}\\"}")', TEST_DATA_REASON],
    ['"{\\"a\\":\\"\\u{1F600}\\"}".as_bytes()', TEST_DATA_REASON],
  ]),
  ...byFile('rust/crates/infra/core/src/logline.rs', [
    ['\'\\u{1f600}\',', TEST_DATA_REASON],
  ]),
  ...byFile('rust/crates/infra/core/src/text_repr.rs', [
    ['[\'\\u{1f600}\', \'\\u{7f}\', \'\\u{1}\', \'\\u{b}\', \'\\u{c}\', \'"\', \'\\\\', TEST_DATA_REASON],
    ['"caf\\u{e9} \\u{2014} \\u{4e2d}\\u{6587} \\u{1f600} \\u{10348}",', TEST_DATA_REASON],
    ['"\\u{0}a\\"b\\\\c\\t\\u{e9}\\u{4e2d}\\u{1f600}~",', TEST_DATA_REASON],
    ['" back\\\\ nl\\newline\\r tab\\t del\\u{7f} \\u{e9} \\u{2014} \\u{1f600}"', TEST_DATA_REASON],
    ['on!("raw \\u{e9} \\u{2014} \\u{1f600} \\u{1} \\u{b} del\\u{7f}"), &STARL', TEST_DATA_REASON],
    ['"\\"raw \\u{e9} \\u{2014} \\u{1f600} \\\\u0001 \\\\u000b del\\u{7f}\\""', TEST_DATA_REASON],
  ]),
  ...byFile('rust/crates/infra/html/src/heading.rs', [
    ['heading_text("<svg><title>Flow</title></svg>', HEADING_FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/infra/html/src/page_assembly.rs', [
    ['let page = page("<svg><title>Flow</title></svg>', HEADING_FIXTURE_REASON],
    ['assert!(page.contains("<svg><title>Flow</title></svg>")', HEADING_FIXTURE_REASON],
  ]),
  ...byFile('rust/crates/infra/html/src/entities.rs', [
    ['0x85 => "\\u{2026}".to_owned(),', TEST_DATA_REASON],
    ['0x9b => "\\u{203a}".to_owned(),', TEST_DATA_REASON],
  ]),
  ...byFile('rust/crates/runtime/services/src/icons.rs', [
    ['_eq!(template.matches(r#"<span class="ar">→</span>"#).count(), 0);', MODULE_REASON],
    ['"<svg class=\\"{class_name}\\" width=\\"{size}\\" height=\\"{size}\\" vi', MODULE_REASON],
    ['.ok_or_else(|| IconError::new(format!("Lucide SVG has no <svg> root: {}", path.display())))?;', MODULE_REASON],
    ['IconError::new(format!("Lucide SVG has an unfinished <svg> root: {}", path.display()))', MODULE_REASON],
    ['tatic v1.76.0 - ISC -->\\n<svg viewBox=\\"0 0 24 24\\"><path d=\\"M18 ', MODULE_REASON],
    ['tatic v1.76.0 - ISC -->\\n<svg viewBox=\\"0 0 24 24\\"><circle cx=\\"1', MODULE_REASON],
  ]),
  ...byFile('rust/crates/runtime/services/src/templating/tests.rs', [
    ['tatic v1.76.0 - ISC -->\\n<svg viewBox=\\"0 0 24 24\\"><path d=\\"M1 2', MODULE_REASON],
    ['tatic v1.76.0 - ISC -->\\n<svg viewBox=\\"0 0 24 24\\"><path d=\\"M3 4', MODULE_REASON],
    ['tatic v1.76.0 - ISC -->\\n<svg viewBox=\\"0 0 24 24\\"><path d=\\"M5 6', MODULE_REASON],
    ['assert!(changed.contains("<path d=\\"M3 4\\"/>"));', MODULE_REASON],
  ]),
  ...byFile('rust/crates/runtime/session-api/src/worker_transcript.rs', [
    ['assert_eq!(run_backend_label(&backends, "pool-a", "member-a"), "Pool A → CC · Member A");', PROSE_REASON],
  ]),
  ...byFile('rust/crates/runtime/store/src/aggregator.rs', [
    ['t!("Backend switched: {} → {}", string_default(event, "from", ""),', PROSE_REASON],
    ['" — {} → {} tokens"', PROSE_REASON],
  ]),
  ...byFile('rust/crates/runtime/store/src/aggregator_tests.rs', [
    ['"Subscription quota reset: switched from CC · Member A (member-a) to Pool A → CC · Member B (member-b); \\', PROSE_REASON],
    ['"Timeout on CC · Member A (member-a): switched to Pool A → CC · Member B (member-b)"', PROSE_REASON],
  ]),
  ...byFile('rust/crates/infra/core/src/config.rs', [
    ['return format!("{} → {member_label}", pool.label);', PROSE_REASON],
    ['"Pool → CC · Fable"', PROSE_REASON],
    ['"Pool → Fable"', PROSE_REASON],
    ['["Pool → CC · Fable".to_string(), "Pool → Fable".to_string()]', PROSE_REASON],
  ]),
  ...byFile('rust/crates/features/web_reply/src/status/tests.rs', [
    ['assert_eq!(body["children"][0]["backend_label"], "Pool A → Member A");', PROSE_REASON],
    ['assert_eq!(body["descendants"][0]["backend_label"], "Pool A → Member A");', PROSE_REASON],
  ]),
  ...byFile('rust/crates/app/server/src/routes/pages.rs', [
    ['["Auto → CC · Opus 5".to_string(), "Auto → Opus 5".to_string()]', PROSE_REASON],
  ]),
  ...byFile('rust/crates/runtime/store/src/events_tests.rs', [
    ['[Status · Waiting on you]\\n1. ▸ Waiting on you · session synthetic · it', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/runtime/store/src/fact_scan.rs', [
    ['us · Waiting on you]\\n1. ▸ Waiting on you · session synthetic · it', CHAT_TEXT_REASON],
    ['us · Waiting on you]\\n1. ▸ Waiting on you · session synthetic · it', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/runtime/store/src/session_take_over_tests.rs', [
    ['[Status · Waiting on you]\\n1. ▸ Waiting on you · session {session_id} · item {}', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/runtime/store/src/status_facts.rs', [
    ['[Status · Waiting on you]\\n1. ▸ Waiting on you · session status-facts-equivalence', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/handoff_tests.rs', [
    ['done_part.ends_with("… (ended with an error, check what took effect)"),', TEST_DATA_REASON],
  ]),
  ...byFile('rust/crates/runtime/store/src/task_tree_tests.rs', [
    ['"{}. ▸ Waiting on you · session synthetic · item {:016x} · since 2', CHAT_TEXT_REASON],
    ['"71. ▸ Waiting on you · session another-session · item fffffffffff', CHAT_TEXT_REASON],
    ['"72. ▸ Waiting on you · session synthetic · item invali', CHAT_TEXT_REASON],
    ['us · Waiting on you]\\n1. ▸ Waiting on you · session synthetic · it', CHAT_TEXT_REASON],
    ['us · Waiting on you]\\n1. ▸ Waiting on you · session synthetic · it', CHAT_TEXT_REASON],
    ['1. ▸ Waiting on you · session synthetic · whole list', CHAT_TEXT_REASON],
    ['1. ▸ Status · session synthetic', CHAT_TEXT_REASON],
    ['1. ▸ Waiting on you · session another-session · item 0123456789abcdef', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/runtime/store/src/waiting_clicks.rs', [
    ['const ANSWER_MARK: &str = "↳";', CHAT_TEXT_REASON],
    ['line.split_once(". ▸ ")?;', CHAT_TEXT_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/handoff.rs', [
    ['format!("{}…", line.chars().take(MAX_SUMMARY_LINE_CHARS).collect::', PROSE_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/report_excerpt.rs', [
    ['{ format!("{short}…") } else { claim.to_string() }', PROSE_REASON],
    ['- five\\n- {short}…\\n\\nSix claims differ.', PROSE_REASON],
  ]),
  ...byFile('rust/crates/runtime/tasks/src/routes.rs', [
    ['us · Waiting on you]\\n1. ▸ Waiting on you · session synthetic-requ', CHAT_TEXT_REASON],
    ['us · Waiting on you]\\n1. ▸ Waiting on you · session synthetic-requ', CHAT_TEXT_REASON],
  ]),
  ...byFile('web/features/artifacts/static/artifact-comments.js', [
    ['NOT_A_QUESTION_ANSWER_PREFIX = NOT_A_QUESTION_LABEL + \' \' + String.fromCharCode(0x2192)', PROSE_REASON],
    ['return label ? \' \\u2192 \' + label : \'\';', PROSE_REASON],
  ]),
  ...byFile('web/features/artifacts/static/artifact-comments-blocks.js', [
    ['_HEAD_CHARS) head = head.slice(0, QUESTION_HEAD_CHARS) + \'\\u2026\';', PROSE_REASON],
    ['return heading ? heading + \' \\u203A \' + question : question;', BREADCRUMB_REASON],
    ['? context + \' \\u203A "\' + quote + \'"\'', BREADCRUMB_REASON],
  ]),
  ...byFile('web/features/artifacts/static/artifact-comments-selection.js', [
    ['chars.slice(0, END_CHARS).join(\'\') + \'…\' + chars.slice(-END_CHARS)', PROSE_REASON],
    ['words = held[0] + (held.length > 2 ? \'” … “\' : \'” “\')', PROSE_REASON],
  ]),
  ...byFile('web/features/artifacts/static/plan-panel.js', [
    ['uestion.length > 40 ? question.slice(0, 40) + \'\\u2026\' : question;', PROSE_REASON],
  ]),
  ...byFile('web/features/chat_threads/templates/chat_threads/listeners.js', [
    ['const edit = listeners.length > 1 ? \'Edit listeners…\' : \'Edit listener…\';', PROSE_REASON],
    ['label: listeners.length ? edit : \'Add listener…\',', PROSE_REASON],
  ]),
  ...byFile('web/features/chat_threads/templates/chat_threads/page_modals.html', [
    ['placeholder="https://…"', PROSE_REASON],
  ]),
  ...byFile('web/features/code_server/static/open-in-code-server.js', [
    ['statusEl.textContent = \'preparing code-server…\';', PROSE_REASON],
  ]),
  ...byFile('web/features/diff_view/static/diff_comments.js', [
    ['lines.push(`   ▸ "${parts[0]}"`);', CHAT_TEXT_REASON],
    ['lines.push(`   ▸ "${parts[0]}`);', CHAT_TEXT_REASON],
    ['lines.push(\'   ↳ suggested replacement:\');', CHAT_TEXT_REASON],
    ['lines.push(`   ↳ ${commentLines[0]}`);', CHAT_TEXT_REASON],
  ]),
  ...byFile('web/features/diff_view/static/diff_comments_editor.js', [
    ['return { text: \'Loading target session…\', loading: true };', PROSE_REASON],
    ['pickerLoading ? { text: \'Loading sessions…\', loading: true }', PROSE_REASON],
    ['const suffix = target ? ` → ${target.name}` : \'\';', PROSE_REASON],
  ]),
  ...byFile('web/features/diff_view/static/diff_page_files.js', [
    ['-center gap-2">${cbIcon(\'loading\', 18, \'spinner\')}Loading…</div>`;', PROSE_REASON],
  ]),
  ...byFile('web/features/diff_view/templates/diff.html', [
    ['<span>Loading files…</span>', PROSE_REASON],
  ]),
  ...byFile('web/features/side_question/static/side-question.js', [
    ['working.append(el(\'span\', \'\', \'Working…\'), button(\'Stop\', () => running.controller.abort()));', PROSE_REASON],
  ]),
  ...byFile('web/features/slack_auto_reply/templates/slack_auto_reply.html', [
    ['setResult(row, \'Posting the sentence to Slack…\', false);', PROSE_REASON],
    ['setResult(row, \'Posted. Checking whether a rule comes out of it…\', false);', PROSE_REASON],
  ]),
  ...byFile('web/features/trace/templates/perfetto.html', [
    [' status_text = (phase ~ "… 0s") if phase else "Downloading trace…"', PROSE_REASON],
    ['updateStatus(`${phase}… ${Math.floor((Date.now() - started) / 1000', PROSE_REASON],
  ]),
  ...byFile('web/features/usage/static/ext_usage.js', [
    ['countEl.textContent = \'×\' + segment.count;', TIMES_REASON],
  ]),
  ...byFile('rust/crates/features/usage/src/initial_strip.rs', [
    ['data-field="summary-count">×{count}</span>', TIMES_REASON],
    ['data-field="summary-count">×2</span>', TIMES_REASON],
    ['Codexmain×2cr 1,234 · plus', TIMES_REASON],
  ]),
  ...byFile('rust/crates/features/taste/src/repeat_input.rs', [
    ['format!("the agent had just written: …{}\\n",', PROSE_REASON],
    ['if !text.contains(\'↳\') {', CHAT_TEXT_REASON],
    ['let item = Regex::new(r"\\n\\s*\\d+\\. ▸")', CHAT_TEXT_REASON],
    ['let answer_end = Regex::new(', CHAT_TEXT_REASON],
    ['let quote_end = Regex::new(r"\\n\\s*↳")', CHAT_TEXT_REASON],
    ['segment.split_once(\'▸\')', CHAT_TEXT_REASON],
    ['rest.split_once(\'↳\')', CHAT_TEXT_REASON],
    ['1. ▸ Which store?\\n↳ keep the file', CHAT_TEXT_REASON],
    ['2. ▸ Ship it?\\n↳ Done\\n3. ▸ Waiting on you', CHAT_TEXT_REASON],
    ['message_text("▸ Ship it?\\n↳ Done")', CHAT_TEXT_REASON],
  ]),
  ...byFile('web/features/usage/templates/token_usage.html', [
    ['&middot; {{ window[0] }} &rarr; {{ window[1] }} {{ zone }}</span>{', PROSE_REASON],
    ['<span class="ts">{{ ctx.to_date.start }} &rarr;</span>', PROSE_REASON],
  ]),
  ...byFile('web/features/voice/static/voice-input.js', [
    ['const VOICE_HINT_WAITING = \'Preparing microphone…\';', PROSE_REASON],
  ]),
  ...byFile('web/features/voice/templates/voice/voice-events.js', [
    ['button.title = \'Preparing microphone…\';', PROSE_REASON],
    ['button.setAttribute(\'aria-label\', \'Preparing microphone…\');', PROSE_REASON],
  ]),
  ...byFile('web/static/js/chat/rendering-messages.js', [
    ['+ \'<span id="\' + id + \'-short"> &hellip; <button type="button"\'', PROSE_REASON],
    ['msg.delivery_status = \'Sending…\';', PROSE_REASON],
    ['+ bold(msg.configured_model) + \' → \' + bold(served) + \'</div>\';', PROSE_REASON],
  ]),
  ...byFile('web/static/js/chat/shared.js', [
    [' `<span id="${id}-short">… <button onclick="document.getElementByI', PROSE_REASON],
    ['\'none\'?\'block\':\'none\'" class="${buttonClass}">Thinking…</button>`;', PROSE_REASON],
  ]),
  ...byFile('web/static/js/chat/status-panel.js', [
    ['return panelLoadingDue ? {mark: \'\\u2026\', text: LOADING_TEXT} : null;', PROSE_REASON],
  ]),
  ...byFile('web/static/js/comment_post.js', [
    ['lines.push((i + 1) + \'. ▸ \' + referenceLines[0]);', CHAT_TEXT_REASON],
    ['lines.push(\'   ↳ \' + answerLines[0]);', CHAT_TEXT_REASON],
  ]),
  ...byFile('web/static/js/concurrency-badge.js', [
    ['setStatus(\'Loading…\');', PROSE_REASON],
    ['const axisTop = `<line class="cb-grid" x1="1" y1="${yAt(maximum)}"', CHART_REASON],
    ['<svg width="${width}" height="${height}" viewBox="0 0 ${width} ${h', CHART_REASON],
    ['<line class="cb-grid" x1="1" y1="${yAt(0)}" x2="${width - 1}" y2="', CHART_REASON],
    ['<path class="cb-area" d="${area}"></path>', CHART_REASON],
    ['<path class="cb-line" d="${averagePath}"></path>', CHART_REASON],
    ['<line class="cb-cursor" x1="0" y1="${plotTop}" x2="0" y2="${plotBo', CHART_REASON],
    ['<circle class="cb-dot-mark" cx="0" cy="0" r="3" visibility="hidden', CHART_REASON],
  ]),
  ...byFile('web/static/js/host-auth-debug.js', [
    ['line.append(\'Debug session opened → \', link);', PROSE_REASON],
  ]),
  ...byFile('web/static/js/icons.js', [
    ['return `<svg class="${className}" width="${size}" height="${size}"', MODULE_REASON],
  ]),
  ...byFile('web/static/js/sidebar/filters.js', [
    ['renderSearchNote(\'Searching…\');', PROSE_REASON],
    ['SEARCH_BODY_LOADING = \'Searching message text…\';', PROSE_REASON],
  ]),
  ...byFile('web/static/js/sidebar/groups-render.js', [
    ['button.textContent = \'Loading…\';', PROSE_REASON],
  ]),
  ...byFile('web/static/js/sidebar/groups.js', [
    ['const prefix = `${poolName} → `;', PROSE_REASON],
    ['session-backend-arrow"> → </span>', PROSE_REASON],
  ]),
  ...byFile('web/static/js/sidebar/modals.js', [
    ['nId, headHtml + taskContextNoteHtml(\'Loading next run context…\'));', PROSE_REASON],
    ['if (bodyEl) bodyEl.innerHTML = taskContextNoteHtml(\'Loading…\');', PROSE_REASON],
  ]),
  ...byFile('web/static/js/sidebar/session-menus.js', [
    ['items.push({label: \'Move to group…\',', PROSE_REASON],
    ['? [{label: \'Move under…\', onSelect: () => openSessionMovePicker(se', PROSE_REASON],
  ]),
  ...byFile('web/features/cron/static/cron.js', [
    ['{label: \'Edit schedule…\', onSelect:', PROSE_REASON],
    ['{label: \'Add schedule…\', onSelect:', PROSE_REASON],
  ]),
  ...byFile('web/features/usage/static/ext_usage.js', [
    ['chip.textContent = name + \' → \' + _formatLocalHM(', PROSE_REASON],
  ]),
  ...byFile('web/static/js/sidebar/session-move.js', [
    ['heading.textContent = \'Move under…\';', PROSE_REASON],
  ]),
  ...byFile('web/static/js/sidebar/session-open.js', [
    ['abel.textContent = \'Opening \' + switchTargetName(sessionId) + \'…\';', PROSE_REASON],
  ]),
  ...byFile('web/static/js/sidebar/session-older.js', [
    ['sentinel.innerHTML = \'Loading older messages&hellip;\';', PROSE_REASON],
  ]),
  ...byFile('web/static/js/release-update.js', [
    ["const UPDATE_PREPARING_LABEL = 'Preparing…';", PROSE_REASON],
  ]),
  ...byFile('web/templates/events_viewer.html', [
    ['placeholder="e.g. user, assistant, result …"', PROSE_REASON],
    ['Loading events…', PROSE_REASON],
    ['ength > PREVIEW_CHARS ? text.slice(0, PREVIEW_CHARS) + \'…\' : text;', PROSE_REASON],
    ['button.textContent = \'Loading…\';', PROSE_REASON],
  ]),
];

function excused(finding) {
  return EXCEPTIONS.some((exception) => exception.file === finding.file && finding.source.includes(exception.text));
}

test('an icon is drawn only by the icon module', () => {
  const found = scanIconUses(ROOT)
    .filter((finding) => !excused(finding))
    .sort((a, b) => (a.file < b.file ? -1 : a.file > b.file ? 1 : a.line - b.line));
  const places = [];
  for (const finding of found) {
    const place = `${finding.file}:${finding.line}`;
    const last = places.at(-1);
    if (last && last.place === place) last.matches.push(finding.match);
    else places.push({ place, matches: [finding.match] });
  }
  const report = places.map(({ place, matches }) => {
    return `  ${place}  ${matches.map((match) => JSON.stringify(match)).join(', ')}`;
  });
  assert.equal(report.length, 0, failure(`${report.length} icon uses are drawn outside the icon module`, report));
});

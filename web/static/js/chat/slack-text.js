// ---------------------------------------------------------------------------
// How the page shows a received Slack message. The stored text is in Slack's own form: a link stands as `<url>` or
// `<url|label>`, and `&`, `<` and `>` of the writer's text stand as `&amp;`, `&lt;` and `&gt;`, so every raw `<` opens
// a token of Slack's. Only http, https and mailto tokens become links. Mentions are named (shared.js). The rest stays
// plain text. rust/crates/features/chat_threads/src/platforms/slack/draft_display.rs reads the same form for a draft.
// ---------------------------------------------------------------------------
(function() {
  const Chat = globalThis.Chat;
  const {escapeHtml, escapeHtmlAttr, mentionNamesText} = Chat;

  // The split alternates plain text with each link's two captures: target, then label.
  const LINK = /<((?:https?:\/\/|mailto:)[^<>|\n]*)(?:\|([^<>\n]*))?>/;
  const ESCAPED = {'&amp;': '&', '&lt;': '<', '&gt;': '>'};
  const unescapeSlack = (text) => text.replace(/&(?:amp|lt|gt);/g, (entity) => ESCAPED[entity]);

  // The message as runs of shown text; a link's run carries its target.
  function slackRuns(content) {
    const parts = String(content).split(LINK);
    const plain = (text) => ({text: unescapeSlack(mentionNamesText(text, 'slack'))});
    const runs = [plain(parts[0])];
    for (let i = 1; i < parts.length; i += 3) {
      const href = unescapeSlack(parts[i]);
      runs.push({href, text: parts[i + 1] ? unescapeSlack(parts[i + 1]) : href}, plain(parts[i + 2]));
    }
    return runs;
  }

  const slackPlainText = (content) => slackRuns(content).map((run) => run.text).join('');

  const slackTextHtml = (content) => slackRuns(content).map(({href, text}) => (href === undefined ? escapeHtml(text)
    : `<a class="platform-link" href="${escapeHtmlAttr(href)}" target="_blank" rel="noopener noreferrer">`
      + `${escapeHtml(text)}</a>`)).join('');

  Chat.wire({}, {slackPlainText, slackTextHtml});
})();

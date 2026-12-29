// ---------------------------------------------------------------------------
// The card of one pull request message. It is read from the stored text alone, so a message stored before the card
// existed draws the same way, and the agent keeps reading that text as it is. The server writes the text
// (rust/crates/features/github/src/listen/news.rs): `<owner>/<repo>#<n> <title>`, the pull request's address, then one
// part per piece of news. The text comes from outside: every string here is escaped, and the Markdown renderer's output
// loses its images, form fields and non-web links.
// ---------------------------------------------------------------------------
(function() {
  const Chat = globalThis.Chat;
  const {escapeHtml, escapeHtmlAttr} = Chat;

  const PULL_URL = /^https:\/\/github\.com\/[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+\/pull\/\d+$/;
  const CUT_NOTE = '[cut; the link has the rest]';
  // A fenced block or an inline code span. A tag inside code stays as written.
  // `from` is the number of the pattern's first group, which its back references count from.
  const codePattern = (from) => {
    const fence = '\\' + from;
    const ticks = '\\' + (from + 1);
    return String.raw`^ {0,3}(\x60{3,}|~{3,})[\s\S]*?(?:^ {0,3}` + fence + String.raw`[ \t]*$|(?![\s\S]))`
      + String.raw`|(\x60+)(?:(?!\n[ \t]*\n)[\s\S])*?` + ticks;
  };
  // A complete comment, or one the length cut left open.
  const CLOSED = String.raw`<!--[\s\S]*?(?:-->|(?=\n\[cut; the link has the rest\]))|<!-?-?(?=\n\[cut;)`;
  const CLOSED_COMMENTS = new RegExp(CLOSED, 'g');
  // In prose, a comment that nothing closes hides the rest of the text. In code, such a `<!--` is what the writer quotes.
  const CODE_OR_COMMENT = new RegExp(String.raw`${codePattern(1)}|(${CLOSED}|<!--[\s\S]*)`, 'gm');
  const CODE_SPLIT = new RegExp(`(${codePattern(2)})`, 'gm');

  // The HTML that bodies carry. Any other `<name>` in prose, such as a generic type, stays text.
  const TAG = new RegExp(String.raw`<(\/?)(a|b|blockquote|br|button|code|dd|del|details|div|dl|dt|em|form|h[1-6]|hr|i|`
    + String.raw`iframe|img|input|ins|kbd|li|ol|p|picture|pre|source|span|strong|sub|summary|sup|table|tbody|td|th|thead|`
    + String.raw`tr|ul)(?=[\s\/>])((?:"[^"]*"|'[^']*'|[^'">])*)>`, 'gi');
  // Marks where a details block opens and closes, so the headline is read from outside of one.
  const OPEN = '\u0001';
  const CLOSE = '\u0002';

  function attribute(attributes, name) {
    const found = new RegExp(String.raw`(?:^|\s)${name}\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s'">]+))`, 'i').exec(attributes);
    return found ? (found[1] ?? found[2] ?? found[3]) : '';
  }

  const withoutClosedComments = (text) => text.replace(CLOSED_COMMENTS, '');
  // A complete comment goes from code too: a body can hold its hidden data there.
  const withoutComments = (text) => text.replace(CODE_OR_COMMENT,
    (match, fence, ticks, comment) => (comment === undefined ? withoutClosedComments(match) : ''));

  // The body as Markdown: no comment, and each HTML tag replaced by the Markdown that reads the same.
  function markdownOf(body) {
    const text = withoutComments(body.replace(/[\u0001\u0002]/g, ''))
      .replace(/<(script|style)\b[^>]*>[\s\S]*?(?:<\/\1\s*>|(?![\s\S]))/gi, (match) => `\`\`\`text\n${match}\n\`\`\``);
    const links = [];
    let inSummary = false;
    const convert = (match, closing, rawName, attributes) => {
      const name = rawName.toLowerCase();
      const end = closing === '/';
      if (name === 'a') {
        if (!end) {
          const href = attribute(attributes, 'href');
          links.push(href);
          return href ? '[' : '';
        }
        const href = links.pop();
        return href ? `](${href.replace(/\)/g, '%29').replace(/\s/g, '%20')})` : '';
      }
      if (name === 'img') return attribute(attributes, 'alt');
      if (name === 'br') return '\n';
      if (name === 'hr') return '\n\n---\n\n';
      if (name === 'details') return end ? `\n${CLOSE}\n` : `\n${OPEN}\n`;
      if (name === 'summary') {
        inSummary = !end;
        return end ? '**\n\n' : '\n\n**';
      }
      if (name === 'b' || name === 'strong') return inSummary ? '' : '**';
      if (name === 'i' || name === 'em') return '*';
      if (name === 'code') return '`';
      if (name === 'li') return end ? '' : '\n- ';
      if (/^h[1-6]$/.test(name)) return end ? '\n\n' : `\n\n${'#'.repeat(Number(name[1]))} `;
      if (['p', 'div', 'table', 'tr', 'ul', 'ol', 'blockquote', 'dl', 'pre'].includes(name)) return '\n\n';
      return ' ';
    };
    // The split alternates prose with code and its two fence captures; tags are rewritten in the prose alone.
    const parts = text.split(CODE_SPLIT);
    let out = '';
    for (let i = 0; i < parts.length; i += 4) {
      out += parts[i].replace(TAG, convert);
      if (parts[i + 1] !== undefined) out += parts[i + 1];
    }
    return out;
  }

  // A line's words without Markdown. A backtick span stays, for the headline to show as code.
  function plainText(line) {
    return line
      .replace(/!\[[^\]]*\]\([^)]*\)/g, '')
      .replace(/\[([^\]]*)\]\([^)]*\)/g, '$1')
      .replace(/^\s*(?:#{1,6}\s+|>\s*|[-*+]\s+|\d+[.)]\s+)+/, '')
      .replace(/\*\*|__/g, '')
      .replace(/^\s*[_*](.*)[_*]\s*$/, '$1')
      .replace(/\s+/g, ' ')
      .trim();
  }

  const LEVEL = 'critical|high|medium|low|major|minor';
  const SEVERITY_LINE = [
    new RegExp(`^(${LEVEL})[ -](?:severity|priority)$`, 'i'),
    new RegExp(`^(?:severity|priority) ?: ?(${LEVEL}|P[0-4])$`, 'i'),
    /^(P[0-4])$/,
    new RegExp(String.raw`^[^|]*\|[^|]*\b(critical|major|minor)\b[^|]*$`, 'i'),
  ];
  const BADGE = new RegExp(String.raw`!\[(?:(P[0-4])(?: badge)?|(${LEVEL})(?:[- ](?:severity|priority))?)\]\(`, 'i');
  const KIND_HEADINGS = ['review', 'review finding', 'finding', 'comment', 'code review', 'review summary', 'summary'];

  function severityName(level) {
    if (/^p\d$/i.test(level)) return level.toUpperCase();
    return level[0].toUpperCase() + level.slice(1).toLowerCase() + ' severity';
  }

  // The words of a line without the emoji and marks around them.
  function bare(line) {
    return plainText(line).replace(/^[^\p{L}\p{N}]+|[^\p{L}\p{N}]+$/gu, '');
  }

  function severityOfLine(line) {
    const words = bare(line);
    for (const pattern of SEVERITY_LINE) {
      const found = pattern.exec(words);
      if (found) return severityName(found[1]);
    }
    return '';
  }

  // The first sentence of a line of prose.
  function firstSentence(line) {
    const end = /[.!?](?=\s|$)|[。！？]/.exec(line.replace(/`[^`]*`/g, (span) => 'x'.repeat(span.length))
      .replace(/\b(?:e\.g|i\.e|vs)\./gi, (abbreviation) => abbreviation.replace(/\./g, 'x')));
    return end ? line.slice(0, end.index + 1) : line;
  }

  // What a card shows of one body: the severity it states, the line that names the problem, and the Markdown that
  // Details holds, without the lines the card already shows.
  function readBody(body) {
    const lines = markdownOf(body).split('\n');
    const shown = new Set();
    let severity = '';
    let headline = '';
    let insideHeadline = '';
    let depth = 0;
    let fence = '';
    let seen = 0;
    for (let i = 0; i < lines.length; i++) {
      const line = lines[i].trim();
      if (line === OPEN) depth += 1;
      else if (line === CLOSE) depth -= 1;
      const fenceMark = /^(`{3,}|~{3,})/.exec(line)?.[1];
      if (fence) {
        if (fenceMark?.startsWith(fence)) fence = '';
        continue;
      }
      if (fenceMark) {
        fence = fenceMark;
        continue;
      }
      if (!line || line === OPEN || line === CLOSE || line === CUT_NOTE || line.startsWith('|') && !severityOfLine(line)
          || /^[-*_=]{3,}$/.test(line)) continue;
      seen += 1;
      if (!severity && seen <= 8 && depth === 0) {
        const badge = BADGE.exec(line);
        if (badge) severity = severityName(badge[1] ?? badge[2]);
      }
      const onlySeverity = seen <= 8 && depth === 0 ? severityOfLine(line) : '';
      if (onlySeverity) {
        severity ||= onlySeverity;
        shown.add(i);
        continue;
      }
      // The problem line is found; the lines after it are read for a severity alone.
      if (headline) {
        if (seen >= 8) break;
        continue;
      }
      let words = plainText(line);
      if (!/[\p{L}\p{N}]/u.test(words)) continue;
      const heading = /^#{1,6}\s/.test(line);
      if (heading && KIND_HEADINGS.includes(bare(line).toLowerCase())) {
        shown.add(i);
        continue;
      }
      if (depth > 0) {
        insideHeadline ||= words;
        continue;
      }
      const tagged = /^\[(P[0-4])\]\s*/.exec(words);
      if (tagged) {
        severity ||= tagged[1];
        words = words.slice(tagged[0].length);
      }
      const wholeLine = heading || /^\*\*(?:(?!\*\*).)+\*\*$/.test(line);
      headline = wholeLine ? words : firstSentence(words);
      if (wholeLine) shown.add(i);
    }
    const rest = lines.filter((line, i) => !shown.has(i)).join('\n')
      .replace(/[\u0001\u0002]/g, '').replace(/\n{3,}/g, '\n\n').trim();
    return {severity, headline: headline || insideHeadline, rest};
  }

  // The renderer escapes raw HTML and builds every tag itself, with escaped attribute values, so these rewrites see
  // the whole of its links, images, form fields and buttons. A `markdown` code block's Render button goes, because a
  // click would parse the outside text again past these checks.
  function safeHtml(markdown) {
    return renderProseMarkdown(markdown)
      .replace(/<img src="[^"]*" alt="([^"]*)"[^>]*>/g, '$1')
      .replace(/<input\b[^>]*>/g, '')
      .replace(/<button\b[^>]*onclick="renderMarkdown\(this\)"[^>]*>Render<\/button>/g, '')
      .replace(/<a href="(?!https?:|mailto:)[^"]*"/gi, '<a');
  }

  function linkHtml(url, labelHtml, extraClass = '') {
    if (!/^https?:\/\//i.test(url)) return labelHtml;
    return `<a class="${extraClass}" href="${escapeHtmlAttr(url)}" target="_blank" rel="noopener noreferrer">`
      + `${labelHtml}</a>`;
  }

  const inlineHtml = (text) => escapeHtml(text).replace(/`([^`]+)`/g, '<code>$1</code>');

  const PART_LABEL = /^\*\*(Review finding|Review|Comment)\*\*(?: \((approved|changes requested)\))?(?: on `([^`\n]*)`)?(?:: |\n|$)/;

  // The parts of a review or comment message. A part begins at its label where the part before it ended with its own
  // address on this pull request, so a body that quotes a label stays whole.
  function bodyParts(lines, pullUrl) {
    const chunks = [[]];
    lines.forEach((line, i) => {
      if (i > 0 && PART_LABEL.test(line) && lines[i - 1].startsWith(pullUrl + '#')) chunks.push([]);
      chunks[chunks.length - 1].push(line);
    });
    return chunks.map((chunk) => {
      const url = chunk.length > 1 && /^https:\/\/github\.com\/\S+$/.test(chunk[chunk.length - 1]) ? chunk.pop() : '';
      const text = chunk.join('\n');
      const label = PART_LABEL.exec(text);
      if (!label) return null;
      const [head, name, verdict, place] = label;
      const kind = verdict ? `Review: ${verdict}` : name;
      return {kind, place: place ?? '', url, ...readBody(text.slice(head.length))};
    });
  }

  // The card's data: the pull request's name line and address, and its parts; null for a text in another form.
  function readNews(content) {
    const lines = String(content).split('\n');
    const [title, url] = lines;
    const rest = lines.slice(2);
    if (!url || !PULL_URL.test(url) || !rest.length) return null;
    const news = {title, url};
    if (rest[0].startsWith('**Check failed**: ')) {
      const checks = [];
      rest.forEach((line, i) => {
        if (line.startsWith('**Check failed**: ')) checks.push({name: line.slice(18), url: rest[i + 1] ?? ''});
      });
      return {...news, parts: checks.map((check) => ({kind: 'Check failed', check}))};
    }
    const fact = /^\*\*(Merged|Closed|Merge conflict)\*\*(?: without merging)?(?: by .*|: (.*))?$/.exec(rest[0]);
    if (fact) {
      const kind = fact[1] === 'Closed' ? 'Closed without merging' : fact[1];
      const headline = fact[2] ? fact[2][0].toUpperCase() + fact[2].slice(1) : '';
      return {...news, parts: [{kind, headline}]};
    }
    const parts = bodyParts(rest, url);
    return parts.every(Boolean) ? {...news, parts} : null;
  }

  const severityHtml = (severity) => {
    const tone = /^(Low|Minor|P3|P4)\b/.test(severity) ? 'pr-severity-low' : 'pr-severity';
    return `<span class="${tone}">${escapeHtml(severity)}</span>`;
  };

  // `lead` is the dot that parts the kind from the writer before it.
  function tagsHtml(kind, severity, lead = '· ') {
    return (kind ? `<span class="pr-kind">${lead}${escapeHtml(kind)}${severity ? ' ·' : ''}</span>` : '')
      + (severity ? severityHtml(severity) : '');
  }

  function detailsHtml(part) {
    if (part.rest === undefined || !(part.rest || part.place || part.url)) return '';
    const place = part.place ? `<p class="pr-place">On <code>${escapeHtml(withoutClosedComments(part.place))}</code></p>` : '';
    // data-raw lets the math pass skip a body that holds no math (markdown-render.js renderChatMath).
    const body = part.rest
      ? `<div class="prose-msg" data-raw="${escapeHtmlAttr(part.rest)}">${safeHtml(part.rest)}</div>` : '';
    const open = part.url ? `<p class="pr-open">${linkHtml(part.url, 'Open on GitHub')}</p>` : '';
    return '<details class="pr-details"><summary>Details</summary><div class="pr-details-body">'
      + place + body + open + '</div></details>';
  }

  function partHtml(part) {
    if (part.check) {
      return `<div class="pr-headline">${linkHtml(part.check.url, escapeHtml(withoutClosedComments(part.check.name)))}</div>`;
    }
    const headline = part.headline ? `<div class="pr-headline">${inlineHtml(withoutClosedComments(part.headline))}</div>` : '';
    return headline + detailsHtml(part);
  }

  // The message's card below the platform badge and writer, `headHtml`.
  function prCardHtml(content, headHtml) {
    const news = readNews(content);
    if (!news) {
      // A text in another form still shows no comment.
      return `<div class="pr-head">${headHtml}</div><div class="whitespace-pre-wrap break-words">`
        + `${escapeHtml(withoutComments(String(content)))}</div>`;
    }
    const {parts} = news;
    const kinds = [...new Set(parts.map((part) => part.kind))];
    const single = parts.length === 1 || parts[0].check;
    const kind = single ? kinds[0]
      : (kinds.length === 1 ? `${parts.length} ${kinds[0].toLowerCase()}s` : '');
    const head = `<div class="pr-head">${headHtml}${tagsHtml(kind, single ? parts[0].severity : '')}</div>`;
    const title = `<div class="pr-title">${linkHtml(news.url, escapeHtml(withoutClosedComments(news.title)))}</div>`;
    const body = single ? parts.map(partHtml).join('') : parts.map((part) => '<div class="pr-part">'
      + `<div class="pr-head">${tagsHtml(part.kind, part.severity, '')}</div>${partHtml(part)}</div>`).join('');
    return head + title + body;
  }

  Chat.wire({}, {prCardHtml, withoutClosedComments});
})();

// ---------------------------------------------------------------------------
// The default session a synthetic home's Talk tab opens and sends to. The server renders it into each page as
// `window.TALK_SESSION` (null when voice.talk.session is unset). The talk harnesses read it from the page the server
// serves, so no check names a session of its own.
// ---------------------------------------------------------------------------

// The server's page at a path, read with the login cookie.
export async function renderedPage(base, accessKey, pathAndQuery) {
  const response = await fetch(`${base}${pathAndQuery}`, {headers: {cookie: `charliebot_access_key=${accessKey}`}});
  if (!response.ok) throw new Error(`${pathAndQuery} answered ${response.status}`);
  return response.text();
}

// The configured default session in a rendered page. A page without it, or one whose config leaves it unset, is a home
// the Talk checks cannot test: the Talk link is shown only when voice.talk.session names a session.
export function configuredSessionId(html) {
  const match = html.match(/window\.TALK_SESSION = ("[^"]+"|null);/);
  if (!match) throw new Error('the page embeds no TALK_SESSION');
  if (match[1] === 'null') throw new Error('voice.talk.session is unset on this home, so Talk cannot be checked');
  return JSON.parse(match[1]);
}

// ---------------------------------------------------------------------------
// The default session a synthetic home's Talk tab opens and sends to. The server renders it into each page as
// `window.TALK_SESSION` when voice.talk.session and voice.talk.speech_model are both set. The talk harnesses read it
// from the page the server serves, so no check names a session of its own.
// ---------------------------------------------------------------------------

// The server's page at a path, read with the login cookie.
export async function renderedPage(base, accessKey, pathAndQuery) {
  const response = await fetch(`${base}${pathAndQuery}`, {headers: {cookie: `charliebot_access_key=${accessKey}`}});
  if (!response.ok) throw new Error(`${pathAndQuery} answered ${response.status}`);
  return response.text();
}

// The configured default session in a rendered page. A page without it is a home the Talk checks cannot test: Talk is
// offered only when voice.talk.session and voice.talk.speech_model are both set.
export function configuredSessionId(html) {
  const match = html.match(/window\.TALK_SESSION = ("[^"]+");/);
  if (!match) throw new Error('no TALK_SESSION on the page: voice.talk.session or voice.talk.speech_model is unset');
  return JSON.parse(match[1]);
}

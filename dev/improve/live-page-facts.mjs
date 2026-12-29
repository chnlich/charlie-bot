// The facts of a rendered page that decide whether it is the CharlieBot app, and the refusal that a capture makes on
// them. The screenshot driver (ux-shot.mjs) and the live capture (scripts/live-shot.mjs) both import it, so each
// capture refuses a page that is not the app by the same rule.
//
// These are page facts, not guard logic: the request guard lives in live-read-guard.mjs. The functions that read the
// rendered page do it through the CDP session's send(method, params), as live-read-guard.mjs does.

// Evaluates EXPRESSION on the page of `send` and returns its value; awaitPromise waits for a promise it evaluates to.
export async function evaluate(send, expression, awaitPromise = false) {
  const result = await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise });
  if (result.exceptionDetails) throw new Error(`page script failed: ${result.exceptionDetails.text}`);
  return result.result.value;
}

// The facts of the rendered page that decide whether it is the app: the access-key login page's form, and the app's
// own access-key prompt when it is showing. The page's shell is no fact here: the server renders standalone pages
// (`/diff`, `/token-usage`, the events viewer) with shells of their own, so the capture tells a served page from an
// unrelated one by the server's access gate instead.
export async function renderedPageFacts(send) {
  return evaluate(send, `(() => {
    const prompt = document.getElementById('auth-overlay');
    return {
      loginForm: document.querySelector('input#k[type="password"]') !== null,
      accessPrompt: prompt !== null && getComputedStyle(prompt).display !== 'none',
    };
  })()`);
}

// The status the view answers to a request that carries no key. Every page the CharlieBot server renders sits behind
// its access gate, so the keyless request draws the 401 the gate answers with; a view that answers 200 to a request
// without the key is an unrelated page the server did not render. The probe runs outside the browser, so it carries
// no key and none of the capture's own interception headers.
export async function gateProbeStatus(url) {
  try {
    const probe = await fetch(url, { redirect: 'manual' });
    return probe.status;
  } catch (error) {
    throw new Error(`the access-gate probe of the view failed: ${error.message}`);
  }
}

// Refuses a capture that is not the app: the view must answer 200, the keyless access-gate probe must answer 401, and
// the rendered page must show neither the access-key login page nor the app's access-key prompt.
export function refuseNonAppPage(status, facts, gateStatus) {
  if (facts.loginForm) throw new Error('the page is the access-key login page, not the app');
  if (status !== 200) throw new Error(`the view answered ${status ?? 'with no status'}, not 200`);
  if (gateStatus !== 401) {
    throw new Error(
      `the page is not the CharlieBot app: the keyless access-gate probe answered ${gateStatus}, not 401`,
    );
  }
  if (facts.accessPrompt) {
    throw new Error("the app's access-key prompt covers the page, so the key was not accepted");
  }
}

// The IHDR width and height of a PNG buffer.
export function pngSize(buffer) {
  const signature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  if (!buffer.subarray(0, 8).equals(signature) || buffer.subarray(12, 16).toString('latin1') !== 'IHDR') {
    throw new Error('the browser returned no PNG capture');
  }
  return { width: buffer.readUInt32BE(16), height: buffer.readUInt32BE(20) };
}

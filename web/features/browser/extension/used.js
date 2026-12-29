// Tells the background that a person used this page: only the fact, never the key, the text or the place.
let told = 0;
function used(event) {
  if (!event.isTrusted || Date.now() - told < 1000) return;
  told = Date.now();
  chrome.runtime.sendMessage('used').catch(() => {});
}
for (const kind of ['pointerdown', 'pointerup', 'keydown']) addEventListener(kind, used, true);

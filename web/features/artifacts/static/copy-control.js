// ---------------------------------------------------------------------------
// The copy control of an artifact page, whose own scripts do not run: <button data-cb-copy="ID"> puts the element with
// that id on the clipboard as rich text and as plain text, and shows the result on the button. It copies through the
// document's copy event, which also works over plain http and in a sandboxed frame.
// ---------------------------------------------------------------------------
(function() {
  const SHOW_MS = 2000;

  function copyElement(source) {
    let written = false;
    const write = (event) => {
      event.clipboardData.setData('text/html', source.outerHTML);
      event.clipboardData.setData('text/plain', source.innerText);
      event.preventDefault();
      written = true;
    };
    document.addEventListener('copy', write);
    const ran = document.execCommand('copy');
    document.removeEventListener('copy', write);
    return ran && written;
  }

  function showResult(button, text) {
    if (button.cbOriginal === undefined) button.cbOriginal = Array.from(button.childNodes);
    clearTimeout(button.cbTimer);
    button.replaceChildren(text);
    button.cbTimer = setTimeout(() => button.replaceChildren(...button.cbOriginal), SHOW_MS);
  }

  document.addEventListener('click', (event) => {
    const button = event.target.closest && event.target.closest('button[data-cb-copy]');
    if (!button) return;
    const source = document.getElementById(button.getAttribute('data-cb-copy'));
    showResult(button, source && copyElement(source) ? 'Copied' : 'Copy failed');
  });
})();

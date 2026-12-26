// ---------------------------------------------------------------------------
// Artifact cards: the loader the chat page's document carries in place of the module.
// ---------------------------------------------------------------------------
// A message shows an artifact card only when it names an artifact page, so a transcript that names none never needs
// the renderer's bytes. This file replaces the include of artifacts/artifact-cards.js, because the template loader
// reads web/templates before the package's templates.
//
// The forward answers every rendered message until the module arrives: it names an artifact page itself, and the
// first message that names one loads the module from there. The module registers its own post-processor when it
// loads, and this forward then does nothing, so no message is processed twice.
//
// The module reads the file-link helpers (Chat.resolveFileServerUrl and the file-server prefixes), and the chat page
// carries a loader in their place, so the file-link module loads first and its helpers exist when this module runs.
//
// The stylesheet that paints the card travels with the module for the same reason: only a message that names an
// artifact page draws one. The Plans panel draws from the same sheet, so its loader calls this one first.
(globalThis.fileLinkFamilyScripts ||= []).push('/static/features/artifacts/artifact-link-family.js');

globalThis.loadArtifactStyles = function() {
  return loadPageStyles('artifacts', ['/static/features/artifacts/artifacts.css'])
    // A stylesheet that fails leaves the card readable and the module worth loading.
    .catch((error) => console.error('artifact cards: ' + error.message));
};

globalThis.loadArtifactCards = function() {
  return loadArtifactStyles().then(loadFileLinks).then(function() {
    return loadPageScripts('artifacts-cards', ['/static/features/artifacts/artifact-cards.js']);
  });
};

// The plan registry the open session's bootstrap answer carries. renderSessionView sets it before the turn engine
// mounts, so a card that renders once the module has loaded reads the registry without waiting for the panel's script.
// A message painted before the module arrives shows each plan's link; a link in a row on screen at the arrival keeps
// its link until a scroll or a resize takes the row off screen (the viewport rule in the module). A page whose answer
// carries no registry sets null, and its cards wait for the panel as before.
let bootstrapPlanSeed = null;

globalThis.seedPlanRegistry = function(sessionId, registry) {
  bootstrapPlanSeed = registry ? {sessionId: sessionId, registry: registry} : null;
};

globalThis.bootstrapPlanRegistry = function(sessionId) {
  return bootstrapPlanSeed && bootstrapPlanSeed.sessionId === sessionId ? bootstrapPlanSeed.registry : null;
};

// An artifact page is an artifacts/<name>.html path, in an anchor's href or in the message's text. A message that
// only says "the artifacts/ directory" names none, and it fetches nothing.
const ARTIFACT_PAGE_SOURCE = /artifacts\/[^/\s"'<>]+\.html/;

Chat.registerMessagePostProcessor(function(root) {
  if (typeof Chat.embedLinkedHtmlArtifacts === 'function') return;
  const anchors = Array.from(root.querySelectorAll('[href*="artifacts/"]'));
  const namesArtifact = anchors.some((anchor) => ARTIFACT_PAGE_SOURCE.test(anchor.getAttribute('href') || ''))
    || ARTIFACT_PAGE_SOURCE.test(root.textContent || '');
  if (!namesArtifact) return;
  // The turn engine builds a message in its own root, and it may move the message into the page before the module
  // arrives. The root's pass embeds a message that still sits in the root; once the root has left the page, the page's
  // pass embeds the messages that moved out of it. A link that a pass has embedded is skipped by the other.
  loadArtifactCards()
    .then(() => {
      Chat.embedLinkedHtmlArtifacts(root, true);
      if (!root.isConnected) Chat.embedLinkedHtmlArtifacts(document, true);
    })
    .catch((error) => console.error('artifact cards:', error));
});

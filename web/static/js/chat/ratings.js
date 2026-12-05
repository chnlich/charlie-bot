
(function() {
  const Chat = globalThis.Chat;
  const escapeHtmlAttr = Chat.escapeHtmlAttr;
  const escapeJsSingleQuoted = Chat.escapeJsSingleQuoted;

let activeRoundRatings = {};

function setActiveRoundRatings(roundRatings) {
  activeRoundRatings = roundRatings || {};
}

function getRoundRating(roundId) {
  return activeRoundRatings[String(roundId)] || null;
}

// The two ratings the server stores and the colors each one takes. Every site reads its rating's entry, so an
// unknown rating fails here instead of wearing the other rating's color.
const RATING_STYLES = new Map([
  ['thumbs_up', { active: 'text-green-400', hover: 'hover:text-green-400' }],
  ['thumbs_down', { active: 'text-red-400', hover: 'hover:text-red-400' }],
]);

function ratingStyle(rating) {
  const style = RATING_STYLES.get(rating);
  if (!style) throw new Error('unknown round rating: ' + rating);
  return style;
}

function roundRatingButtonClass(buttonRating, activeRating) {
  const style = ratingStyle(buttonRating);
  const active = buttonRating === activeRating;
  return 'round-rating-button p-0.5 text-sm leading-none transition-colors duration-150 ' + (active ? style.active : 'text-slate-500 ' + style.hover);
}

function renderRoundRatingButtons(sessionId, roundId) {
  const activeRating = getRoundRating(roundId);
  const sessionArg = escapeJsSingleQuoted(sessionId);
  const roundKey = String(roundId);
  const roundArg = escapeJsSingleQuoted(roundKey);
  const sharedAttrs = ' data-round-rating-session="' + escapeHtmlAttr(sessionId) + '"'
    + ' data-round-rating-event="' + escapeHtmlAttr(roundKey) + '"';
  return '<button type="button" data-round-rating="thumbs_up"' + sharedAttrs
    + ' aria-pressed="' + String(activeRating === 'thumbs_up') + '"'
    + ' onclick="rateRound(\'' + sessionArg + '\', \'' + roundArg + '\', \'thumbs_up\')"'
    + ' class="' + roundRatingButtonClass('thumbs_up', activeRating) + '" title="Thumbs up">'
    + cbIcon('rate-up', 14) + '</button>'
    + '<button type="button" data-round-rating="thumbs_down"' + sharedAttrs
    + ' aria-pressed="' + String(activeRating === 'thumbs_down') + '"'
    + ' onclick="rateRound(\'' + sessionArg + '\', \'' + roundArg + '\', \'thumbs_down\')"'
    + ' class="' + roundRatingButtonClass('thumbs_down', activeRating) + '" title="Thumbs down">'
    + cbIcon('rate-down', 14) + '</button>';
}

// A button already in its state is not written: the open session's poll repaints every round button, and a write to a
// button whose state is unchanged still rewrites its node.
function applyRoundRatingButtonState(btn, activeRating) {
  const buttonRating = btn.dataset.roundRating;
  const style = ratingStyle(buttonRating);
  const isActive = buttonRating === activeRating;
  if (btn.getAttribute('aria-pressed') === String(isActive)) return;
  btn.classList.toggle('text-slate-500', !isActive);
  btn.classList.toggle(style.active, isActive);
  btn.classList.toggle(style.hover, !isActive);
  btn.setAttribute('aria-pressed', String(isActive));
}

function updateRoundRatingButtons(sessionId, roundId, activeRating) {
  const roundKey = String(roundId);
  document.querySelectorAll('[data-round-rating]').forEach(btn => {
    if (btn.dataset.roundRatingSession === String(sessionId) && btn.dataset.roundRatingEvent === roundKey) {
      applyRoundRatingButtonState(btn, activeRating);
    }
  });
}

function refreshAllRoundRatingButtons(root) {
  root.querySelectorAll('[data-round-rating]').forEach(btn => {
    applyRoundRatingButtonState(btn, getRoundRating(btn.dataset.roundRatingEvent));
  });
}

// A rating shows on its buttons only after the server answers with it. A refused or failed write leaves the buttons as
// they were and shows the refusal in the page toast above the composer.
async function rateRound(sessionId, roundId, rating) {
  const roundKey = String(roundId);
  const nextRating = activeRoundRatings[roundKey] === rating ? null : rating;
  try {
    const res = await fetch('/api/sessions/' + sessionId + '/rounds/' + encodeURIComponent(roundKey) + '/rate', {
      method: 'POST',
      headers: JSON_HEADERS,
      body: JSON.stringify({rating: nextRating}),
    });
    if (!res.ok) throw new Error(await refusalDetail(res, 'Rate round failed'));
    const session = await res.json();
    if (SESSION_ID !== sessionId) return;
    setActiveRoundRatings(session.round_ratings || {});
    updateRoundRatingButtons(sessionId, roundKey, getRoundRating(roundKey));
  } catch (err) {
    console.error('Rate round failed:', err);
    showToast(err.message, true, {aboveComposer: true});
  }
}

const GLOBALS = {
  setActiveRoundRatings,
  rateRound,
};
const CHAT_ONLY = {
  renderRoundRatingButtons,
  refreshAllRoundRatingButtons,
};
Chat.wire(GLOBALS, CHAT_ONLY);

})();

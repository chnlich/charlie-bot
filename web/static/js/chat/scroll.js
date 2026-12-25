
(function() {
  const Chat = globalThis.Chat;

// ---------------------------------------------------------------------------
// Scroll-to-bottom floating button
// ---------------------------------------------------------------------------
function showScrollToBottom() {
  const btn = document.getElementById('scroll-to-bottom');
  if (btn && btn.classList.contains('hidden')) btn.classList.remove('hidden');
}

function hideScrollToBottom() {
  const btn = document.getElementById('scroll-to-bottom');
  if (btn && !btn.classList.contains('hidden')) btn.classList.add('hidden');
}

function scrollToBottom() {
  const container = document.getElementById('messages');
  const engine = Chat.activeTurnEngineFor(container);
  if (engine) {
    // The engine owns the pin state: the jump re-arms following and marks its
    // own write so the echo is not read as user activity.
    engine.jumpToBottom();
  } else if (container) {
    container.scrollTop = container.scrollHeight;
  }
  hideScrollToBottom();
}

// The button itself. A reader who presses it leaves the open's "new since" divider, so the divider scroll ends
// before the jump; the automatic callers of scrollToBottom leave it in force.
function pressScrollToBottom() {
  const engine = Chat.activeTurnEngineFor(document.getElementById('messages'));
  if (engine) engine.releaseNewSinceScroll();
  scrollToBottom();
}

// Shared post-render scroll rule. *wasAtBottom* is the pin state each render
// path captured before mutating the container: reading it afterwards would
// see the grown scrollHeight. A render landing while the reader is pinned
// keeps them at the bottom. One landing while they scrolled up raises the
// jump button instead of yanking them down. Under the turn engine the pin
// state is the engine's user-intent flag, and the jump routes through it so
// the write stays an engine write.
function restoreBottomPin(container, wasAtBottom, forceScroll) {
  const engine = Chat.activeTurnEngineFor(container);
  if (engine) {
    if (forceScroll || wasAtBottom) {
      engine.jumpToBottom();
    } else if (container.clientHeight > 0) {
      // A hidden list (the Status view) has no viewport to jump from. The
      // return sets the button from the engine's pin state.
      showScrollToBottom();
    }
    return;
  }
  if (forceScroll || wasAtBottom) {
    container.scrollTop = container.scrollHeight;
  } else {
    showScrollToBottom();
  }
}

// Runs `change`, which shows, hides or resizes the pending-triggers tray above the message list. The list's top moves
// with the tray, so an unchanged scrollTop would move every row on screen: the scrollTop moves by the height the tray
// gained or lost, and the rows keep their place. A reader at the bottom stays at the bottom, and a reader scrolled up
// keeps the rows they read. The exception is a reader at the top with the first row already whole in view: the rows
// move down with the list, because a scrollTop moved back up would push the first row under the list's top edge. The
// state is read before the change: a viewport that grows when the tray hides is clamped by the browser during the
// change, and the clamp must not count as a move. A list still held at the open's "new since" divider keeps the
// divider at its place under the list's top instead.
function keepRowsWhileTrayChanges(change) {
  const list = document.getElementById('messages');
  const tray = document.getElementById('pending-triggers-tray');
  const top = list.scrollTop;
  const atBottom = top + list.clientHeight >= list.scrollHeight - 1;
  const firstRow = list.querySelector('[data-message-id]');
  const firstRowInView = firstRow !== null
    && firstRow.getBoundingClientRect().top >= list.getBoundingClientRect().top;
  const heightBefore = tray.getBoundingClientRect().height;
  const engine = Chat.activeTurnEngineFor(list);
  const atDivider = Boolean(engine) && engine.holdsNewSinceScroll();
  change();
  const heightAfter = tray.getBoundingClientRect().height;
  if (heightAfter === heightBefore) return;
  if (atDivider && engine.applyNewSinceScroll()) return;
  if (firstRowInView && !atBottom) return;
  list.scrollTop = top + heightAfter - heightBefore;
}

// Hide the button when user scrolls back to bottom
document.addEventListener('DOMContentLoaded', () => {
  const container = document.getElementById('messages');
  if (container) {
    container.addEventListener('scroll', () => {
      // Under the turn engine the button tracks the user's pin intent (a
      // reader paused inside the 150px geometry band is still reading).
      // Legacy views keep the geometry band.
      const engine = Chat.activeTurnEngineFor(container);
      if (engine ? engine.pinnedIntent : shouldAutoScroll(container)) hideScrollToBottom();
    });
  }
});

Chat.wire({
  showScrollToBottom,
  scrollToBottom,
  pressScrollToBottom,
  restoreBottomPin,
}, {
  hideScrollToBottom,
  keepRowsWhileTrayChanges,
});

})();

// The trial talk's side column: what the talk handed to other sessions and whether an answer came, and in orange
// what still needs Chao on the screen. The look route's answer is {waiting, handed}, newest first; the page's timer
// hands each answer to show. This module owns only the column: it draws the newest three of each list, keeps the
// talk's scroll and the keyboard focus across a redraw, and opens a handed session the way a sidebar pick does. On a
// phone it shows fewer handed entries, and counts the rest, so that the first waiting item is in view.

(function talkTrialSide() {
  const MAX = 3;
  const PHONE = window.matchMedia('(max-width: 768px)');

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  // The link a waiting item opens in a new tab: an http(s) address, absolute or same-site. Anything else — a
  // javascript: or data: address among them — draws no link and opens nothing.
  function itemHref(item) {
    const link = waitingPageLink(item.link, item.session_id) || item.link;
    if (typeof link !== 'string' || link === '') return null;
    let url;
    try {
      url = new URL(link, location.origin);
    } catch (error) {
      return null;
    }
    return url.protocol === 'http:' || url.protocol === 'https:' ? url.href : null;
  }

  function chevron() {
    const slot = el('span', 'trial-chev');
    slot.innerHTML = cbIcon('disclosure', 20);
    return slot;
  }

  function handedRow(item) {
    const row = el('a', 'trial-item');
    row.href = `/?session=${encodeURIComponent(String(item.session_id ?? ''))}`;
    row.dataset.sideKey = `handed:${item.session_id ?? ''}`;
    const text = el('span', 'trial-item-text');
    text.append(el('strong', '', item.title), el('small', '', item.session_name));
    row.append(
      text,
      el('span', `trial-pill ${item.done ? 'trial-done' : 'trial-working'}`, item.done ? 'Done' : 'Working'),
      chevron());
    row.addEventListener('click', (event) => {
      // The sidebar's pick opens the session through switchSession, which ends the talk; the href stays as the
      // no-handler fallback.
      if (typeof switchSession !== 'function') return;
      event.preventDefault();
      switchSession(item.session_id);
    });
    return row;
  }

  function waitingRow(item) {
    const row = el('a', 'trial-item trial-needs');
    row.dataset.sideKey = `waiting:${item.item_id ?? ''}`;
    const href = itemHref(item);
    if (href) {
      row.href = href;
      row.target = '_blank';
      row.rel = 'noopener noreferrer';
    }
    const text = el('span', 'trial-item-text');
    text.append(
      el('em', '', 'Needs you on screen'),
      el('strong', '', item.text),
      el('small', '', item.session_name));
    row.append(text, chevron());
    return row;
  }

  function moreLine(count) {
    return el('p', 'trial-more', `+${count} more`);
  }

  // Draws the handed rows that leave the first waiting item whole and in view on a phone, and the "+N more" line
  // under them. A column that is not on screen yet measures nothing and keeps every row.
  function fitHanded(side) {
    const rows = [...side.querySelectorAll('.trial-item:not(.trial-needs)')];
    if (!rows.length) return;
    const total = Number(side.dataset.handed);
    const needs = side.querySelector('.trial-needs');
    const draw = (shown) => {
      rows.forEach((row, i) => { row.hidden = i >= shown; });
      side.querySelector('.trial-handed-more')?.remove();
      if (total > shown) {
        const more = moreLine(total - shown);
        more.classList.add('trial-handed-more');
        rows[rows.length - 1].after(more);
      }
    };
    const cut = () => needs.getBoundingClientRect().bottom - side.getBoundingClientRect().top + side.scrollTop
      > side.clientHeight + 0.5;
    let shown = rows.length;
    draw(shown);
    while (PHONE.matches && needs && shown > 0 && cut()) draw(--shown);
  }

  // What the column draws of one answer: the shown entries and the "+N more" counts, so an answer that changes
  // only past the newest three redraws nothing.
  function projection(handed, waiting) {
    return JSON.stringify([
      handed.slice(0, MAX).map((item) => [item.session_id, item.session_name, item.title, !!item.done]),
      handed.length,
      waiting.slice(0, MAX).map((item) => [item.item_id, item.session_id, item.session_name, item.text, itemHref(item)]),
      waiting.length,
    ]);
  }

  function render(side, handed, waiting) {
    if (!handed.length && !waiting.length) {
      side.hidden = true;
      side.replaceChildren();
      delete side.dataset.drawn;
      return;
    }
    side.hidden = false;
    const active = document.activeElement;
    const refocus = active && side.contains(active) ? active.dataset.sideKey : null;
    const scrollTop = side.scrollTop;
    side.replaceChildren();
    if (handed.length) {
      side.append(el('h2', 'trial-side-title', 'Handed off'));
      for (const item of handed.slice(0, MAX)) side.append(handedRow(item));
    }
    for (const item of waiting.slice(0, MAX)) side.append(waitingRow(item));
    if (waiting.length > MAX) side.append(moreLine(waiting.length - MAX));
    side.dataset.handed = handed.length;
    fitHanded(side);
    side.scrollTop = scrollTop;
    if (refocus) {
      for (const node of side.querySelectorAll('[data-side-key]')) {
        if (node.dataset.sideKey === refocus) {
          node.focus({preventScroll: true});
          break;
        }
      }
    }
  }

  // The talk's part of the screen whose size changes the room the column has: it appears with the first talk line and
  // follows the window.
  let watched = null;
  function watch(side) {
    if (watched === side.parentElement) return;
    watched = side.parentElement;
    new ResizeObserver(() => fitHanded(side)).observe(watched);
  }

  window.talkTrialSide = {
    // The route's answer, or nothing: no data and two empty lists both leave the column absent.
    show(data) {
      const side = document.getElementById('talk-trial-side');
      if (!side) return;
      watch(side);
      const waiting = Array.isArray(data?.waiting) ? data.waiting : [];
      const handed = Array.isArray(data?.handed) ? data.handed : [];
      const key = projection(handed, waiting);
      if (side.dataset.drawn === key) return;
      // The column narrows or widens the log, which rewraps its lines: a log at its newest line stays there.
      const log = document.getElementById('talk-trial-log');
      const atNewest = log.scrollHeight - log.scrollTop - log.clientHeight < 8;
      render(side, handed, waiting);
      if (atNewest) log.scrollTop = log.scrollHeight;
      if (!side.hidden) side.dataset.drawn = key;
    },
  };
})();

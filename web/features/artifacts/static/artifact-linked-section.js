if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    // A stamped link carries its section as `&section=` (artifact-link.js), so the scroll the browser makes for `#<name>`
    // is made here. How far the page scrolls depends on the room the rail leaves it, so the rail's owner calls
    // keepLinkedSection each time it has given the page its room. The first act of the reader ends that for good.
    const stamped = /&section=([^&]+)/.exec(window.location.hash);
    let sectionId = stamped ? decodeURIComponent(stamped[1]) : null;
    let placed = null;

    function readPlace() {
      const {scrollTop, scrollHeight, clientHeight} = document.body;
      return {top: scrollTop, room: scrollHeight - clientHeight};
    }

    function keepLinkedSection() {
      if (sectionId === null) return;
      const section = document.getElementById(sectionId);
      if (!section) return;
      // A smooth scroll would still be under way when its place is read.
      section.scrollIntoView({block: 'start', behavior: 'instant'});
      placed = readPlace();
    }

    function endKeeping() {
      sectionId = null;
    }

    // Some scrolls come with no input event: find in page, or a tap on a phone's status bar. The browser also moves the
    // page by itself when its content changes size, and that changes the room too.
    function endKeepingOnScroll() {
      if (sectionId === null || placed === null) return;
      const now = readPlace();
      if (now.room === placed.room && now.top !== placed.top) endKeeping();
      else placed = now;
    }

    if (sectionId !== null) {
      for (const type of ['pointerdown', 'wheel', 'keydown']) {
        window.addEventListener(type, endKeeping, {capture: true, passive: true, once: true});
      }
      window.addEventListener('scroll', endKeepingOnScroll, true);
    }
    Object.assign(window.__cbcArtifactParts, {keepLinkedSection});
  })();
}

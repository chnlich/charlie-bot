(() => {
  const toggle = document.getElementById('header-details-toggle');
  if (!toggle) return;

  const main = toggle.closest('main');

  function setExpanded(expanded) {
    main.classList.toggle('mobile-details-open', expanded);
    toggle.setAttribute('aria-expanded', String(expanded));
  }

  toggle.addEventListener('click', () => {
    setExpanded(toggle.getAttribute('aria-expanded') !== 'true');
  });
  document.addEventListener('charliebot:session-switched', () => setExpanded(false));
})();

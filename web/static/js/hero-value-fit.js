// Fits the hero values of the token-usage page to their cards. On the desktop layout a value keeps its CSS size while
// its text fits the value's box, which is the card's content box. A wider value shrinks, alone, until its text ends
// inside that box. Its line box keeps the height it has at the CSS size, so the card and the cards beside it keep
// their heights. The touch layouts keep their own size, so the fit does not run there.
(() => {
  // The complement of the touch layouts' media query in token_usage.html, so the two always agree.
  const DESKTOP = matchMedia('not all and (max-width: 1024px)');
  // The most a shrunk text may fall short of the edge, in px, and the proportional steps the fit takes.
  const SLACK = 0.25;
  const ROUNDS = 8;
  const values = [...document.querySelectorAll('.heroCard .val')];

  const textWidth = (val) => {
    const range = document.createRange();
    range.selectNodeContents(val);
    return range.getBoundingClientRect().width;
  };

  const fitValue = (val) => {
    const box = val.getBoundingClientRect().width;
    let size = parseFloat(getComputedStyle(val).fontSize);
    let width = textWidth(val);
    if (width <= box) return;
    // The value is at its CSS size here, so its box is the natural line box. Pinning the line box to that height
    // keeps the card's height exactly, where the computed line-height would round by a fraction of a pixel.
    val.style.setProperty('--val-line', `${val.getBoundingClientRect().height}px`);
    for (let round = 0; round < ROUNDS && (width > box || box - width > SLACK); round += 1) {
      size = Math.floor((size * box / width) * 100) / 100;
      val.style.setProperty('--val-size', `${size}px`);
      width = textWidth(val);
    }
    if (width > box) {
      const excess = (width - box).toFixed(2);
      throw new Error(`hero value ${val.textContent.trim()} is ${excess} px wider than its box at ${size} px`);
    }
  };

  const fitAll = () => {
    for (const val of values) {
      val.style.removeProperty('--val-size');
      val.style.removeProperty('--val-line');
    }
    if (DESKTOP.matches) values.forEach(fitValue);
  };

  fitAll();
  DESKTOP.addEventListener('change', fitAll);
  const resizes = new ResizeObserver(fitAll);
  document.querySelectorAll('.heroCard').forEach((card) => resizes.observe(card));
})();

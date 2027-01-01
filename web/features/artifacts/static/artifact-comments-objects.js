// Passages that hold no text of their own: a picture (img, canvas, svg diagram) and a formula on its own line. This
// file says which element a click on one picks, what a quote says about it, and where its Ask now mark hangs. It also
// holds the two text rules that go with them: a quote holds each formula once, and a heading's number is part of the
// heading.
if (!framed || _hasPanelReviewMarker(window.location.hash)) {
  (function() {
    const {cleanText, hasOwnText, isLayerNode, GLOBAL_PREFIX} = window.__cbcArtifactParts;
    var QUOTE_CHARS = 400;
    // The largest box of an icon in a line of text, a link or a button: a line high, or small both ways.
    var LINE_HIGH = 32;
    var SMALL = 48;
    var OUTERMOST_FORMULAS = '.katex-display,.katex,math';
    // Digits, or Chinese numerals one to ten, each with the stop that may follow it (U+3001 is the Chinese list comma).
    var SECTION_NUMBER = /^\s*(\d+(\.\d+)*[.\u3001)]?|[\u4e00\u4e8c\u4e09\u56db\u4e94\u516d\u4e03\u516b\u4e5d\u5341]+\u3001?)\s*$/;

    function tagOf(el) {
      return String(el.tagName || '').toLowerCase();
    }

    function outermost(el, wanted) {
      var found = null;
      for (; el && el !== document.body; el = el.parentElement) {
        if (wanted(el)) found = el;
      }
      return found;
    }

    function isFormula(el) {
      return tagOf(el) === 'math' || el.classList.contains('katex') || el.classList.contains('katex-display');
    }

    function isDisplayFormula(el) {
      return el.classList.contains('katex-display') || (tagOf(el) === 'math' && el.getAttribute('display') === 'block');
    }

    function isSvg(el) {
      return tagOf(el) === 'svg';
    }

    function isPictureTag(el) {
      var tag = tagOf(el);
      return tag === 'img' || tag === 'canvas' || tag === 'svg';
    }

    function isIcon(el) {
      // An image still loading has no size yet.
      if (tagOf(el) === 'img' && !el.complete) return false;
      var rect = el.getBoundingClientRect();
      // An svg that only defines shapes draws nothing.
      if (rect.width < 1 || rect.height < 1) return true;
      if (rect.height > LINE_HIGH && (rect.width > SMALL || rect.height > SMALL)) return false;
      var holder = el.parentElement;
      if (tagOf(holder) === 'picture') holder = holder.parentElement;
      return Boolean(el.closest('a,button,summary,label')) || hasOwnText(holder);
    }

    // 'Picture', 'Formula', or null for every other element, and for a part of a picture or of a formula.
    function objectKind(el) {
      var picture = isPictureTag(el);
      if (!picture && !isFormula(el)) return null;
      if (outermost(el.parentElement, function(up) { return isFormula(up) || isSvg(up); })) return null;
      if (picture) return isIcon(el) ? null : 'Picture';
      return isDisplayFormula(el) ? 'Formula' : null;
    }

    // A page can draw one figure twice, for wide and for narrow windows, and show one of them. A folded block's
    // content keeps its own display, so a fold changes no number.
    function isShown(el) {
      for (; el && el !== document.documentElement; el = el.parentElement) {
        if (window.getComputedStyle(el).display === 'none') return false;
      }
      return true;
    }

    // Where the search for the passage of a click on `target` starts: the picture or formula itself, or else the
    // nearest element outside any formula and icon.
    function passageStart(target) {
      var formula = outermost(target, isFormula);
      if (formula) return isDisplayFormula(formula) ? formula : formula.parentElement;
      if (tagOf(target) === 'picture') target = target.querySelector('img');
      var picture = outermost(target, isSvg) || (isPictureTag(target) ? target : null);
      if (!picture) return target;
      return isIcon(picture) ? picture.parentElement : picture;
    }

    // The walk over the page's passages does not enter a formula or an svg.
    function isSealed(el) {
      return isFormula(el) || isSvg(el);
    }

    function texOf(formula) {
      var source = formula.querySelector('annotation[encoding="application/x-tex"]');
      return source ? source.textContent.trim() : '';
    }

    function captionOf(el) {
      var figure = el.closest('figure');
      var caption = figure && figure.querySelector('figcaption');
      return caption ? quoteOf(caption) : '';
    }

    function labelsOf(svg) {
      return Array.from(svg.querySelectorAll('text,foreignObject'))
        .map(function(label) { return label.textContent.trim(); }).filter(Boolean).join(' ');
    }

    function fileNameOf(el) {
      var address = el.currentSrc || el.getAttribute('src') || '';
      if (!address || address.indexOf('data:') === 0) return '';
      return decodeURIComponent(address.split(/[?#]/)[0].split('/').pop());
    }

    function pictureWords(el) {
      var title = isSvg(el) && el.querySelector(':scope > title');
      return captionOf(el) || el.getAttribute('alt') || el.getAttribute('aria-label') || el.getAttribute('title') ||
        (title ? title.textContent : '') || (isSvg(el) ? labelsOf(el) : '') || fileNameOf(el);
    }

    function objectQuote(el, kind) {
      var peers = Array.from(document.querySelectorAll('img,canvas,svg,math,.katex-display')).filter(function(other) {
        return !isLayerNode(other) && objectKind(other) === kind && isShown(other);
      });
      var words = kind === 'Picture' ? pictureWords(el)
        : texOf(el) || el.getAttribute('alttext') || el.textContent;
      return ('[' + kind + ' ' + (peers.indexOf(el) + 1) + '] ' + words.replace(/\s+/g, ' ').trim()).trim()
        .slice(0, QUOTE_CHARS);
    }

    // KaTeX draws a formula and also carries it as MathML with its TeX source, so the text of a passage holds it
    // twice. The quote holds the TeX source in its place.
    function textWithFormulasOnce(el) {
      var text = el.innerText || el.textContent || '';
      var from = 0;
      el.querySelectorAll(OUTERMOST_FORMULAS).forEach(function(formula) {
        if (formula.parentElement.closest(OUTERMOST_FORMULAS)) return;
        var tex = texOf(formula);
        var drawn = (formula.innerText || formula.textContent).trim();
        var at = tex && drawn ? text.indexOf(drawn, from) : -1;
        if (at === -1) return;
        text = text.slice(0, at) + tex + text.slice(at + drawn.length);
        from = at + tex.length;
      });
      return text.trim().slice(0, QUOTE_CHARS).replace(/\s+/g, ' ');
    }

    function quoteOf(el) {
      var kind = objectKind(el);
      if (kind) return objectQuote(el, kind);
      return el.querySelector(OUTERMOST_FORMULAS) ? textWithFormulasOnce(el) : cleanText(el, QUOTE_CHARS);
    }

    // Whether a stored `quote` names the passage `el`. A draft or answer kept before quotes held a formula once has
    // the passage's whole text.
    function holdsQuote(el, quote) {
      return quoteOf(el) === quote || (!objectKind(el) && cleanText(el, QUOTE_CHARS) === quote);
    }

    function isHeadingNumber(el) {
      if (!SECTION_NUMBER.test(el.textContent || '')) return false;
      var heading = el.parentElement;
      while (heading && !/^h[1-6]$/.test(tagOf(heading))) heading = heading.parentElement;
      return Boolean(heading) && hasOwnText(heading);
    }

    // A picture or a MathML formula cannot hold a button, so its mark stands right after it.
    function hangMark(block, mark) {
      if (!objectKind(block)) {
        if (mark.parentNode !== block) block.appendChild(mark);
        return;
      }
      mark.cbcBlock = block;
      mark.setAttribute('data-object', '');
      if (block.nextSibling !== mark) block.after(mark);
    }

    function blockOfMark(mark) {
      return mark.cbcBlock || mark.parentElement;
    }

    // An icon is told from a picture by its size, so kept passages are looked for once the images have theirs.
    function whenSized(find) {
      if (Array.from(document.images).every(function(image) { return image.complete; })) find();
      else window.addEventListener('load', find, {once: true});
    }

    Object.assign(window.__cbcArtifactParts, {
      objectKind, isShown, passageStart, isSealed, quoteOf, holdsQuote, isHeadingNumber, hangMark, blockOfMark,
      whenSized,
    });
  })();
}

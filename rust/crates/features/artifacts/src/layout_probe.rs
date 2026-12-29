//! The layout probe that `height_report` runs inside its page load: the script, the widths it lays the page out at,
//! and the faults it reports.

use serde::Deserialize;

/// The widths the layout probe lays a page out at, in CSS pixels: a full-HD desktop and a phone.
pub(crate) const LAYOUT_WIDTHS_PX: [usize; 2] = [1920, 411];

const PROBE_SCRIPT: &str = r##"  // Lays the loaded page out at each width and lists the blocks that leave the page's column or widen the page.
  function layoutFaults(frame) {
    const doc = frame.contentDocument;
    const view = frame.contentWindow;
    // A phone's scrollbar overlays the page; a headless one would take 15 px of the probed width.
    const bars = doc.createElement('style');
    bars.textContent = 'html::-webkit-scrollbar{width:0;height:0}';
    doc.documentElement.appendChild(bars);
    const faults = [];
    for (const width of {widths}) {
      frame.style.width = width + 'px';
      faults.push(...faultsAt(doc, view, width));
    }
    return faults;
  }
  function faultsAt(doc, view, width) {
    const root = doc.documentElement;
    const main = doc.querySelector('main');
    const header = doc.querySelector('header');
    const units = [];
    const collect = (parent, inMain) => {
      for (const child of parent.children) {
        if (['SCRIPT', 'STYLE', 'TEMPLATE'].includes(child.tagName)) continue;
        if (child === main) collect(child, true);
        else if (!inMain && ((main && child.contains(main)) || (header && child !== header && child.contains(header)))) {
          collect(child, false);
        } else units.push({block: child, inMain, ...extent(child, view)});
      }
    };
    collect(doc.body, false);
    const faults = [];
    if (main) {
      const boxes = [main, header].filter(Boolean).map((box) => box.getBoundingClientRect());
      const left = Math.min(...boxes.map((box) => box.left));
      const right = Math.max(...boxes.map((box) => box.right));
      for (const unit of units) {
        if (unit.right === null || unit.block.tagName === 'FOOTER') continue;
        const astray = !unit.inMain && unit.block !== header;
        const before = left - unit.left;
        const after = unit.right - right;
        const px = Math.max(before, after);
        // Older pages put the title, metadata and source notes alongside main.
        const accessory = unit.block.matches('h1, p.sub, p.meta, div.foot') && !unit.block.querySelector('section');
        if (px <= 2 && (!astray || accessory)) continue;
        faults.push({width, kind: astray ? 'astray' : 'outside', block: blockLabel(unit.block),
          part: tagLabel(before > after ? unit.leftPart : unit.rightPart), px: Math.max(0, Math.round(px))});
      }
    }
    const over = root.scrollWidth - root.clientWidth;
    const clipped = [root, doc.body].some((el) => ['hidden', 'clip'].includes(view.getComputedStyle(el).overflowX));
    if (over > 1 && !clipped) {
      // A box that is laid out but not painted still widens the page, so it counts here.
      const widest = units.map((unit) => ({block: unit.block, ...extent(unit.block, view, true)}))
        .filter((unit) => unit.right !== null).sort((a, b) => b.right - a.right)[0];
      faults.push({width, kind: 'scroll', block: widest ? blockLabel(widest.block) : 'body',
        part: widest ? tagLabel(widest.rightPart) : 'body', px: Math.round(over)});
    }
    return faults;
  }
  // The horizontal reach of what the reader sees of a block: a scroll or clip box bounds its own content, and closed
  // folds, hidden elements, fixed elements and content parked left of the page count for nothing.
  function extent(block, view, laidOut = false) {
    const doc = block.ownerDocument;
    const reach = {left: null, right: null, leftPart: block, rightPart: block};
    const take = (rect, from, to, part) => {
      const left = Math.max(rect.left, from);
      const right = Math.min(rect.right, to);
      if (rect.width <= 1 || rect.height <= 1 || right <= left || right <= 0) return;
      if (reach.left === null || left < reach.left) Object.assign(reach, {left, leftPart: part});
      if (reach.right === null || right > reach.right) Object.assign(reach, {right, rightPart: part});
    };
    const walk = (el, from, to) => {
      const style = view.getComputedStyle(el);
      if (style.position === 'fixed' || style.display === 'none') return;
      const shown = laidOut || (style.visibility === 'visible' && style.opacity !== '0');
      const rect = el.getBoundingClientRect();
      if (shown) take(rect, from, to, el);
      if (!laidOut && style.opacity === '0') return;
      // overflow applies to neither a box-less element nor an inline one.
      if (style.overflowX !== 'visible' && !['contents', 'inline'].includes(style.display)) {
        // An svg clips what it draws, so its own box is all a reader sees.
        if (el.tagName === 'svg') return;
        from = Math.max(from, rect.left);
        to = Math.min(to, rect.right);
      }
      const folded = el.tagName === 'DETAILS' && !el.open;
      for (const child of el.childNodes) {
        if (folded && child.nodeName !== 'SUMMARY') continue;
        if (child.nodeType === 1) walk(child, from, to);
        else if (shown && child.nodeType === 3 && child.data.trim()) {
          const range = doc.createRange();
          range.selectNodeContents(child);
          for (const line of range.getClientRects()) take(line, from, to, el);
        }
      }
    };
    walk(block, -Infinity, Infinity);
    return reach;
  }
  function tagLabel(el) {
    const first = el.getAttribute('class')?.trim().split(/\s+/)[0];
    return el.tagName.toLowerCase() + (first ? '.' + first : '');
  }
  function blockLabel(block) {
    const head = block.tagName === 'SECTION' ? block.querySelector('h2') : null;
    if (!head) return tagLabel(block);
    const number = head.querySelector('.n')?.textContent.trim() ?? '';
    const title = [...head.childNodes].filter((node) => !node.classList?.contains('n'))
      .map((node) => node.textContent).join('').trim().slice(0, 40);
    return `section ${number} 「${title}」`.replace('  ', ' ');
  }
"##;

/// The probe's functions, with the widths filled in.
pub(crate) fn probe_script() -> String {
  PROBE_SCRIPT.replace("{widths}", &format!("{LAYOUT_WIDTHS_PX:?}"))
}

/// One block that the probe found broken at one width.
#[derive(Deserialize)]
pub(crate) struct LayoutFault {
  pub(crate) width: usize,
  kind: FaultKind,
  block: String,
  part: String,
  px: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum FaultKind {
  /// A block of the body that is not inside `main`.
  Astray,
  /// A block whose content reaches past the column of the header and `main`.
  Outside,
  /// The page scrolls sideways.
  Scroll,
}

impl LayoutFault {
  pub(crate) fn describe(&self) -> String {
    let Self { width, block, part, px, .. } = self;
    match self.kind {
      FaultKind::Astray => {
        format!("at {width} px, {block} is not inside <main> ({px} px outside the page's column)")
      }
      FaultKind::Outside => {
        format!(
          "at {width} px, {block} runs {px} px outside the page's column (widest part: {part})"
        )
      }
      FaultKind::Scroll => {
        format!(
          "at {width} px, the page scrolls sideways by {px} px (widest block: {block}, widest part: {part})"
        )
      }
    }
  }
}

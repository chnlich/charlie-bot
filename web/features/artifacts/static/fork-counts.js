// The resolved-fork contract of an artifact page, the browser side of rust/crates/features/artifacts/src/fork_resolved.rs.
// A div.fork block is resolved when it carries the resolved class or holds a p.resolved. The option picks and the
// tray's counts read each block through this one predicate, so a settled block gets no pick and no open count.
(function() {
  'use strict';

  function isResolved(fork) {
    if (fork.classList.contains('resolved')) return true;
    var marks = fork.querySelectorAll('.resolved');
    for (var i = 0; i < marks.length; i++) {
      if (marks[i].tagName === 'P') return true;
    }
    return false;
  }

  // The open and resolved fork counts of the page under root, as {open, resolved}.
  function countForks(root) {
    var blocks = root.querySelectorAll('.fork');
    var forks = 0;
    var resolved = 0;
    for (var i = 0; i < blocks.length; i++) {
      if (blocks[i].tagName !== 'DIV') continue;
      forks += 1;
      if (isResolved(blocks[i])) resolved += 1;
    }
    return {open: forks - resolved, resolved: resolved};
  }

  window.CbcForkCounts = {isResolved: isResolved, countForks: countForks};
})();

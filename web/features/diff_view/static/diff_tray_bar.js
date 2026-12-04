// The /diff page's pending tray, folded to one line at the foot of the page. The line names the pending count and the
// target, with Send and the Show list control beside them. Show list opens the list, the target picker, the overall
// comment and Clear above the line; Hide list folds it again. The page scrolls inside #diff-scroll, which ends at the
// tray's top edge, so no code line passes under the tray.
(() => {
  const PREFIX = 'cbdc';
  let expanded = false;
  let expandButton;
  let expandIcon;
  let expandLabel;
  let onToggle = () => {};

  installStyles();

  // The header and the Show list control share one row. The folded tray lays both beside Send; the open tray keeps them
  // on the header's line.
  function mountHeader(header, toggled) {
    onToggle = toggled;
    const head = document.createElement('div');
    head.className = `${PREFIX}-tray-head`;
    expandIcon = document.createElement('span');
    expandIcon.className = `${PREFIX}-icon`;
    expandLabel = document.createElement('span');
    expandButton = document.createElement('button');
    expandButton.type = 'button';
    expandButton.className = `${PREFIX}-tray-expand`;
    expandButton.append(expandIcon, expandLabel);
    expandButton.addEventListener('click', () => {
      expanded = !expanded;
      onToggle();
    });
    head.append(header, expandButton);
    return head;
  }

  // The tray's mode follows the pending count. With nothing pending the tray folds, so the next comment shows the line.
  function sync(tray, pendingCount) {
    if (pendingCount === 0) expanded = false;
    tray.dataset.cbdcMode = expanded ? 'expanded' : 'collapsed';
    expandIcon.innerHTML = cbIcon(expanded ? 'expand-up' : 'expand-down', 12);
    expandLabel.textContent = expanded ? 'Hide list' : 'Show list';
    expandButton.setAttribute('aria-expanded', String(expanded));
    // The error toast lifts above the line, so it does not cover the line's text or Send.
    document.body.style.setProperty('--cbdc-tray-h', `${pendingCount > 0 ? tray.offsetHeight : 0}px`);
  }

  function installStyles() {
    const style = document.createElement('style');
    style.textContent = `
      .${PREFIX}-tray {
        flex: none; display: none; flex-direction: column; gap: 8px; overflow: hidden; max-height: 50vh;
        margin: 0 8px 8px; padding: 8px 10px; border: 1px solid #cbd5e1; border-radius: 9px;
        background: white; color: #0f172a; box-shadow: 0 -2px 10px rgba(15, 23, 42, .08);
        font: 12px/1.4 system-ui, sans-serif;
      }
      .${PREFIX}-tray-head { display: flex; align-items: center; gap: 8px; min-width: 0; }
      .${PREFIX}-tray-head .${PREFIX}-tray-header { flex: 1 1 auto; min-width: 0; font-size: 13px; }
      .${PREFIX}-tray-expand { flex: none; white-space: nowrap; }
      .${PREFIX}-icon { display: inline-flex; vertical-align: middle; margin-right: 5px; }
      .${PREFIX}-icon:empty { display: none; }
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] {
        flex-direction: row; flex-wrap: wrap; align-items: center; gap: 6px 8px; padding: 7px 10px; max-height: none;
      }
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-tray-head { display: contents; }
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-tray-header { flex: 1 1 0; min-width: 0; font-size: 13px; }
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-tray-expand { order: 3; }
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-tray-actions { display: contents; }
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-send { order: 2; }
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-target,
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-overall,
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-list,
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-tray-clear { display: none !important; }
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-notice,
      .${PREFIX}-tray[data-cbdc-mode="collapsed"] .${PREFIX}-reason { order: 4; flex: 1 1 100%; }
    `;
    document.head.appendChild(style);
  }

  window.__cbdcTrayBar = { mountHeader, sync };
})();

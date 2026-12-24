// `talk=1` in the address is the talk mode: written while the Talk tab is the visible one, removed when the person
// leaves it, and put back after a session switch rewrites the address. A reload with the flag lands on the tab.
function talkWriteParam(on) {
  const url = new URL(location.href);
  if ((url.searchParams.get('talk') === '1') === on) return;
  if (on) url.searchParams.set('talk', '1');
  else url.searchParams.delete('talk');
  history.replaceState(history.state, '', url.href);
}

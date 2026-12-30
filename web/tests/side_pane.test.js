// The side pane's two rules that would break without a visible error: which session a framed page sends its comments
// to (side-pane.js), and which windows have room for the pane (side-pane-open.js).
'use strict';
const assert = require('node:assert/strict');
const test = require('node:test');
const vm = require('node:vm');

const {readStatic} = require('./lib/static_sources');

function loadPane() {
  const context = vm.createContext({
    URL,
    window: {
      location: new URL('http://pane.test/?session=open'),
      addEventListener() {},
      matchMedia: () => ({matches: true, addEventListener() {}}),
    },
    MutationObserver: class { observe() {} },
    document: {
      addEventListener() {},
      documentElement: {classList: {toggle() {}}},
      getElementById: () => ({addEventListener() {}}),
    },
  });
  for (const name of ['artifact-link.js', 'utils.js', 'side-pane-open.js', 'side-pane.js']) vm.runInContext(readStatic(name), context);
  return context.SidePane;
}

test('a framed or tabbed page takes the open session, whatever session its link names', () => {
  const pane = loadPane();
  const artifact = pane.sidePaneTarget('/absolute_filepath/s/other/artifacts/a.html#cbsession=other&cbpanel=1');
  assert.equal(new URL(pane.pageAddress(artifact, 'open', true)).hash, '#cbsession=open&cbpanel=1');
  assert.equal(new URL(pane.pageAddress(artifact, 'open', false)).hash, '#cbsession=open');
  artifact.itemSession = 'child';
  assert.equal(new URL(pane.pageAddress(artifact, 'open', true)).hash, '#cbsession=child&cbpanel=1');
  assert.equal(new URL(pane.pageAddress(artifact, 'open', false)).hash, '#cbsession=child');
  // A section survives each stamp: a plain link, and one the page's maker already stamped.
  for (const fragment of ['#fork-2', '#cbsession=maker&section=fork-2&cbpanel=1']) {
    const linked = pane.sidePaneTarget('/absolute_filepath/s/other/artifacts/a.html' + fragment);
    linked.itemSession = 'child';
    assert.equal(new URL(pane.pageAddress(linked, 'open', true)).hash, '#cbsession=child&section=fork-2&cbpanel=1');
  }
  const diff = pane.sidePaneTarget('/diff?repo=%2Fr&base=main&head=x&session=other');
  assert.equal(new URL(pane.pageAddress(diff, 'open', true)).searchParams.get('session'), 'open');
});

test('only artifact pages and repo diffs of this server open in the pane', () => {
  const pane = loadPane();
  for (const href of ['/diff', '/?session=x', '/absolute_filepath/a/b.html',
    'http://elsewhere.test/absolute_filepath/a/artifacts/b.html']) {
    assert.equal(pane.sidePaneTarget(href), null, href);
  }
});

test('the pane keeps both minimums, covering the sidebar before it gives up', () => {
  const {sidePaneRoom} = loadPane();
  assert.equal(sidePaneRoom(1920, 596).coversSidebar, false);
  assert.equal(sidePaneRoom(1432, 596).coversSidebar, true);
  assert.equal(sidePaneRoom(1306, 596), null);
});

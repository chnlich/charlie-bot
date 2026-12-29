// The settings page: the list of servers with their state, and the form that adds one.
const STATES = {ready: 'Ready', unreachable: 'Cannot reach', wrong_code: 'Wrong code'};
const element = id => document.getElementById(id);

function part(tag, className, text) {
  const made = document.createElement(tag);
  made.className = className;
  made.textContent = text;
  return made;
}

async function draw() {
  const {servers, stopped} = await chrome.storage.local.get({servers: [], stopped: false});
  const {states} = await chrome.storage.session.get({states: {}});
  const rows = servers.map(server => {
    const state = stopped ? 'stopped' : states[server.id];
    const who = part('div', 'who', '');
    who.append(part('span', 'name', server.name),
      part('span', 'state ' + state, stopped ? 'Stopped' : STATES[state] || 'Connecting'),
      part('span', 'address', server.address));
    const remove = part('button', 'remove', 'Remove');
    remove.onclick = () => chrome.runtime.sendMessage({remove: server.id});
    const row = document.createElement('li');
    row.append(who, remove);
    return row;
  });
  if (!rows.length) {
    const none = document.createElement('li');
    none.append(part('span', 'none', 'No server yet. Each server shows its code on its "Connect Chrome" page.'));
    rows.push(none);
  }
  element('list').replaceChildren(...rows);
}

element('add').addEventListener('submit', async event => {
  event.preventDefault();
  element('error').textContent = '';
  element('submit').disabled = true;
  const answer = await chrome.runtime.sendMessage({add: {name: element('name').value, code: element('code').value}});
  element('submit').disabled = false;
  if (answer.error) element('error').textContent = answer.error;
  else element('add').reset();
});

chrome.storage.onChanged.addListener(draw);
draw();

// The host configuration as the Talk dev scripts read it (dev/talk-score, fake-voice.js).
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {execFileSync} = require('node:child_process');

const CONFIG_HOME = process.env.CHARLIEBOT_HOME || path.join(os.homedir(), '.charliebot');

// The host configuration as YAML: the evaluated config.star, else config.yaml as it is; empty without either.
function configText() {
  const star = path.join(CONFIG_HOME, 'config.star');
  if (fs.existsSync(star)) return execFileSync('charliebot', ['release-helper', 'config-render', star], {encoding: 'utf8'});
  const yaml = path.join(CONFIG_HOME, 'config.yaml');
  return fs.existsSync(yaml) ? fs.readFileSync(yaml, 'utf8') : '';
}

// The smallest YAML reader the scripts need: nested `key:` maps down to a scalar, for the dotted paths of the
// host configuration. Lists and comments are not walked.
function yamlGet(text, dotted) {
  const root = {};
  const stack = [{indent: -1, node: root}];
  for (const raw of text.split('\n')) {
    const line = raw.replace(/#.*$/, '');
    const m = line.match(/^(\s*)([A-Za-z0-9_.-]+):\s*(.*)$/);
    if (!m) continue;
    const indent = m[1].length;
    const [, , key, value] = m;
    while (stack.length > 1 && stack[stack.length - 1].indent >= indent) stack.pop();
    const parent = stack[stack.length - 1].node;
    if (value === '') {
      parent[key] = {};
      stack.push({indent, node: parent[key]});
    } else {
      parent[key] = value.trim().replace(/^(['"])(.*)\1$/, '$2');
    }
  }
  let node = root;
  for (const seg of dotted.split('.')) {
    if (node == null || typeof node !== 'object') return null;
    node = node[seg];
  }
  return typeof node === 'string' ? node : null;
}

// `ui.user_name`, or null when it is unset.
function userName() {
  if (!['config.star', 'config.yaml'].some(file => fs.existsSync(path.join(CONFIG_HOME, file)))) return null;
  const ui = execFileSync('charliebot', ['config', 'get', 'ui'], {encoding: 'utf8'});
  return JSON.parse(ui).user_name ?? null;
}

module.exports = {configText, yamlGet, userName};

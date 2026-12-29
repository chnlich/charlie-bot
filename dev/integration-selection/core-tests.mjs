// The Core critical tests: the group ci.yml runs on every pull request. A pre-land run leaves them out, so build hosts
// do not repeat them. A push to main still runs them, because select.mjs does not read this module.

import { readFileSync } from 'node:fs';
import path from 'node:path';

const RUST_TERM = /^(?:package|binary_id)\(=([\w-]+(?:::[\w/-]+)?)\)$/;
const NODE_STEP = 'Core critical node tests';
const WRAPPER_LINE = /^(?:\/\/.*|import '(\.\/[^']+)';|)$/;

// ci.yml's Core group: `packages` and `binaries` of CORE_TESTS, and the files of the Node step.
export function coreTests(repositoryRoot) {
  const workflow = readFileSync(path.join(repositoryRoot, '.github/workflows/ci.yml'), 'utf8');
  const block = /^( +)CORE_TESTS: >-\n((?:\1 +.*\n)+)/m.exec(workflow)?.[2];
  if (block === undefined) throw new Error('ci.yml has no CORE_TESTS block');
  const packages = [];
  const binaries = [];
  for (const term of block.split('+').map((part) => part.trim())) {
    const id = RUST_TERM.exec(term)?.[1];
    if (id === undefined) throw new Error(`ci.yml CORE_TESTS has a term the pre-land run cannot leave out: ${term}`);
    (term.startsWith('package(') ? packages : binaries).push(id);
  }
  const step = workflow.split(/\n\s*- name: /).find((candidate) => candidate.startsWith(`${NODE_STEP}\n`));
  const nodeFiles = step?.match(/dev\/[\w./-]+\.test\.mjs/g);
  if (!nodeFiles) throw new Error(`ci.yml has no "${NODE_STEP}" step that names a test`);
  return { packages, binaries, nodeFiles };
}

// Whether a Node file runs only Core files: one of them, or an integration wrapper that does nothing but import them.
export function isCoreNodeFile(file, core, repositoryRoot) {
  if (core.nodeFiles.includes(file)) return true;
  if (!core.nodeFiles.some((target) => file === target.replace(/\.test\.mjs$/, '.integration.test.mjs'))) return false;
  const lines = readFileSync(path.join(repositoryRoot, file), 'utf8').split('\n').map((line) => WRAPPER_LINE.exec(line));
  const imports = lines.filter((match) => match?.[1] !== undefined)
    .map((match) => path.posix.join(path.posix.dirname(file), match[1]));
  return lines.every(Boolean) && imports.length > 0 && imports.every((target) => core.nodeFiles.includes(target));
}

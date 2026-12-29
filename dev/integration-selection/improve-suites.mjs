// The dev/improve suites a pre-land run adds to the mapping's selection when a diff touches the kit. A push to main runs
// them in ci.yml's node-integration-support job. The Core critical ones also run on a pull request, and run-pre-land.mjs
// leaves those out (core-tests.mjs).

import { readFileSync } from 'node:fs';
import path from 'node:path';

// ci.yml owns the list of the kit's Node suites that drive no browser and that no fast CI job runs.
const NODE_STEP = 'Run dev/improve suites without a browser';
const INTEGRATION_TEST = /^dev\/improve\/.*\.integration\.test\.mjs$/;
const SHELL_TEST = /^dev\/improve\/[^/]+\.test\.sh$/;
// A build host's run has no user systemd manager (round-job, round-memory) and no git history (merge-safety-replay), so
// these fail there on every tree. CI on main still runs them.
const HOST_BOUND = new Set(['merge-safety-replay', 'round-job', 'round-memory']
  .map((name) => `dev/improve/${name}.test.sh`));

function nodeSuites(trackedFiles, repositoryRoot) {
  const step = readFileSync(path.join(repositoryRoot, '.github/workflows/ci.yml'), 'utf8')
    .split(/\n\s*- name: /).find((candidate) => candidate.startsWith(`${NODE_STEP}\n`));
  const files = step?.match(/dev\/improve\/[\w./-]+\.test\.mjs/g);
  if (!files) throw new Error(`ci.yml has no "${NODE_STEP}" step that names a dev/improve test`);
  // An integration file of the kit can import one of these suites. The mapping selects it for any kit change, so naming
  // the suite too would run its tests twice.
  const imported = new Set(trackedFiles.filter((file) => INTEGRATION_TEST.test(file)).flatMap((file) =>
    [...readFileSync(path.join(repositoryRoot, file), 'utf8').matchAll(/^import '(\.\/[^']+)';/gm)]
      .map((match) => path.posix.join(path.posix.dirname(file), match[1]))));
  return files.filter((file) => !imported.has(file));
}

export function improveSuites(changedFiles, trackedFiles, repositoryRoot) {
  if (!changedFiles.some((file) => file.startsWith('dev/improve/'))) return { nodeFiles: [], shellFiles: [] };
  return {
    nodeFiles: nodeSuites(trackedFiles, repositoryRoot),
    shellFiles: trackedFiles.filter((file) => SHELL_TEST.test(file) && !HOST_BOUND.has(file)).sort(),
  };
}

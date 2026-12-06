// The one rule for the Chrome binary that the poor-network bench and its tests drive. chrome.mjs re-exports
// chromeBinary(), and chrome-binary-path.mjs prints it for run.sh, so every path resolves the same binary.
//
// POOR_NETWORK_CHROME, when it is set, names the binary and is used as given. A path that is not an executable file is
// an error that names the variable; no other browser stands in for it.
//
// Unset, the bench browser is used: the Playwright Chromium build the bench pins, in the Playwright cache under the
// user's home. The bench pins the build, so a newer build in the cache does not change its browser.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const BENCH_CHROMIUM_BUILD = 'chromium-1248';

// Whether `file` is a regular file this user can execute. A missing path or one without the permission is not, and any
// other failure to look at the path is raised.
function isExecutableFile(file) {
  try {
    fs.accessSync(file, fs.constants.X_OK);
  } catch (error) {
    if (error.code === 'ENOENT' || error.code === 'EACCES') {
      return false;
    }
    throw error;
  }
  return fs.statSync(file).isFile();
}

// The path of the Chrome binary the bench drives. It throws when the rule names no binary.
export function chromeBinary() {
  const explicit = process.env.POOR_NETWORK_CHROME;
  if (explicit !== undefined) {
    if (!isExecutableFile(explicit)) {
      throw new Error(`POOR_NETWORK_CHROME names no executable Chrome binary: ${explicit}`);
    }
    return explicit;
  }
  // Playwright's Linux build directory holds one `chrome-linux*` directory, such as chrome-linux-arm64 on arm64 hosts.
  const build = path.join(os.homedir(), '.cache', 'ms-playwright', BENCH_CHROMIUM_BUILD);
  const binaries = fs.existsSync(build)
    ? fs.readdirSync(build)
      .filter((name) => name.startsWith('chrome-linux'))
      .map((name) => path.join(build, name, 'chrome'))
      .filter(isExecutableFile)
    : [];
  if (binaries.length !== 1) {
    throw new Error(
      `POOR_NETWORK_CHROME is unset, so the bench browser ${BENCH_CHROMIUM_BUILD} is used, but ${build} holds `
      + `${binaries.length} Chrome binaries where one is expected; set POOR_NETWORK_CHROME to a Chrome binary`,
    );
  }
  return binaries[0];
}

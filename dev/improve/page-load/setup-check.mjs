// The setup dry run of a --preload-pair side. dev/improve/trial-side.sh runs it under a scratch HOME before the
// bench lock is taken, so a variable that the pair needs or a Chrome that does not start stops the side before it
// waits for the lock.
//
//   HOME=<scratch dir> node setup-check.mjs --only-row NAME
//
// NAME is a repeat row: chat-repeat, events-repeat or home-repeat. The dry run resolves each variable it can read
// before the lock, by the rule that the pair itself uses: IMPROVE_KIT_REVISION (pageloads.mjs kitRevisionOf),
// IMPROVE_KIT_DIR and IMPROVE_MOCK_HOME (both directories), and the Chrome binary (chromeBinary: POOR_NETWORK_CHROME,
// or the bench build under the HOME it is given). The serve URL and its auth header come from the trial after the
// lock, so the dry run cannot read them. Then it starts the bench Chrome once through launchBrowser on a blank page,
// reads the page's URL and shuts Chrome down. The proxy flag names a loopback port that nothing listens on: a blank
// page loads nothing through it. Two inputs that the side reads after the lock resolve here too: IMPROVE_BROWSER, the
// Chrome that the request capture starts (capture-requests.mjs), and mock-home on PATH, which the mock-home check runs.
// Both come from side-env.sh for a round side, so a missing one is named before the lock is taken.
//
// It prints `SETUP CHECK PASS chrome=<version> binary=<path> row=<NAME>` and exits 0. A failed check prints
// `setup check failed: <reason>` and exits 1. A usage error exits 2.
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { chromeBinary, launchBrowser } from '../../poor-network/chrome.mjs';
import { kitRevisionOf, rowOf } from './pageloads.mjs';

const USAGE = 'usage: HOME=<scratch dir> node setup-check.mjs --only-row NAME  (NAME is a repeat row)';
// The launch names a certificate's public key that no page uses: the dry run loads no TLS page.
const PLACEHOLDER_SPKI = Buffer.alloc(32).toString('base64');

// Reads the one switch, --only-row NAME, and refuses any row that is not a repeat row.
// Returns { row, name } or { usage }.
export function parseArgs(argv) {
  if (argv.length !== 2 || argv[0] !== '--only-row') return { usage: USAGE };
  let row;
  try {
    row = rowOf(argv[1]);
  } catch (error) {
    return { usage: `${error.message}; ${USAGE}` };
  }
  if (row.kind !== 'repeat') return { usage: `${argv[1]} is not a repeat row; ${USAGE}` };
  return { row, name: argv[1] };
}

// The directory that a variable names. An unset variable or one that is not a directory throws, and names it.
function requiredDir(env, name) {
  const value = env[name];
  if (value === undefined || value === '') throw new Error(`${name} must be set`);
  if (!fs.statSync(value, { throwIfNoEntry: false })?.isDirectory()) {
    throw new Error(`${name} is not a directory: ${value}`);
  }
  return value;
}

// Whether `file` is a regular file this user can execute. Mirrors chrome-binary.mjs, which keeps its copy unexported.
function isExecutableFile(file) {
  try {
    fs.accessSync(file, fs.constants.X_OK);
  } catch (error) {
    if (['ENOENT', 'EACCES', 'ENOTDIR'].includes(error.code)) return false;
    throw error;
  }
  return fs.statSync(file).isFile();
}

// The Chrome that the request capture starts. side-env.sh sets it for a round side, and capture-requests.mjs refuses to
// run without it.
function requiredBrowser(env) {
  const value = env.IMPROVE_BROWSER;
  if (value === undefined || value === '') throw new Error('IMPROVE_BROWSER must be set');
  if (!isExecutableFile(value)) throw new Error(`IMPROVE_BROWSER names no executable Chrome binary: ${value}`);
}

// The command that the side's mock-home check runs by name: it must resolve to an executable in a PATH directory.
function requiredOnPath(env, name) {
  const dirs = (env.PATH ?? '').split(path.delimiter).filter((dir) => dir !== '');
  if (!dirs.some((dir) => isExecutableFile(path.join(dir, name)))) {
    throw new Error(`${name} is not on PATH as an executable file`);
  }
}

// A loopback port that nothing listens on: the port that the dry run's proxy flag names.
function unusedPort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

// Runs the dry run and returns the exit code. A failure throws, and the caller prints it.
export async function main(argv) {
  const parsed = parseArgs(argv);
  if (parsed.usage !== undefined) {
    console.error(parsed.usage);
    return 2;
  }
  // Each check throws on a missing or malformed variable, and names it.
  kitRevisionOf(process.env);
  requiredDir(process.env, 'IMPROVE_KIT_DIR');
  requiredDir(process.env, 'IMPROVE_MOCK_HOME');
  const binary = chromeBinary();
  requiredBrowser(process.env);
  requiredOnPath(process.env, 'mock-home');
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'setup-check-'));
  try {
    const browser = await launchBrowser({
      binary,
      proxyPort: await unusedPort(),
      userDataDir: path.join(scratch, 'profile'),
      logPath: path.join(scratch, 'chrome.log'),
      trustedSpki: PLACEHOLDER_SPKI,
    });
    try {
      const page = await browser.newPage();
      const href = await page.evaluate('location.href');
      if (href !== 'about:blank') throw new Error(`the blank page reads ${href}, not about:blank`);
      console.log(`SETUP CHECK PASS chrome=${browser.version} binary=${binary} row=${parsed.name}`);
    } finally {
      await browser.shutdown();
    }
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
  return 0;
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main(process.argv.slice(2)).then(
    (code) => {
      process.exitCode = code;
    },
    (error) => {
      console.error(`setup check failed: ${error.message}`);
      process.exitCode = 1;
    },
  );
}

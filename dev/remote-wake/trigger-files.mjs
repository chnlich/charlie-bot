// The trigger files of one session's trigger directory, as the bench reads them while the server runs.
//
// The server renames an ended trigger file from the directory into its ended/ subdirectory, and never back. A release
// from before that layout keeps every file at the top. So the top is listed and read first, ended/ second, and a file
// name counts once: a file that moves in between is still found, and found once.

import fs from 'node:fs';
import path from 'node:path';

const ENDED_DIR_NAME = 'ended';

function jsonNames(dir) {
  try {
    return fs.readdirSync(dir).filter((name) => name.endsWith('.json'));
  } catch (error) {
    if (error.code === 'ENOENT') {
      return [];
    }
    throw error;
  }
}

export function listTriggerNames(dir) {
  return [...new Set([...jsonNames(dir), ...jsonNames(path.join(dir, ENDED_DIR_NAME))])];
}

// `use` applied to the file's path at the top, or under ended/ when it is not at the top. A file in neither place
// throws the ENOENT of the second try.
function atTriggerFile(dir, name, use) {
  try {
    return use(path.join(dir, name));
  } catch (error) {
    if (error.code !== 'ENOENT') {
      throw error;
    }
    return use(path.join(dir, ENDED_DIR_NAME, name));
  }
}

export function readTriggerRecord(dir, name) {
  return atTriggerFile(dir, name, (file) => JSON.parse(fs.readFileSync(file, 'utf8')));
}

// Copy every trigger file to the place under `target` that it had under `source` when it was copied.
function copyTriggerFiles(source, target) {
  for (const name of listTriggerNames(source)) {
    atTriggerFile(source, name, (file) => {
      fs.cpSync(file, path.join(target, path.relative(source, file)), { preserveTimestamps: true });
    });
  }
}

// Copy a server's sessions directory to `target`, replacing it. The server is still running and may move a trigger file
// during the copy, which a recursive copy can miss, so the trigger directories are copied on their own.
export function copySessions(source, target) {
  fs.rmSync(target, { recursive: true, force: true });
  fs.cpSync(source, target, {
    recursive: true,
    preserveTimestamps: true,
    filter: (file) => path.basename(file) !== 'triggers',
  });
  // The store also keeps files of its own here, such as .counter; only a directory is a session.
  for (const entry of fs.readdirSync(source, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      copyTriggerFiles(path.join(source, entry.name, 'triggers'), path.join(target, entry.name, 'triggers'));
    }
  }
}

#!/usr/bin/env node
// Prints the files that the charliebot server binary embeds at build time: one repository path per line, sorted, for
// the union of the commits named. The side check passes the binary's commit and the side's commit, so the set covers
// what either tree embeds. Every input is read from the commit's own objects, never from the working tree.
//
// The set has two sources:
//
// - The web files that build.rs of charliebot-server embeds. The names are the COMPRESSED and PASS_THROUGH lists of
//   rust/crates/app/server/src/inline_js/names.rs. Each name resolves the way build.rs resolves it: the first tier that
//   holds it, among web/templates, the templates of each package, web/static and the static trees of each package.
//   Packages are the directories under web/features and web/backends. Two holders in one tier fail, as build.rs does.
// - The files that production Rust code includes with include_str!, include_bytes! or include!. Production code is what
//   dev/improve/rust-production-scan.mjs yields, so test items and files under tests/ stay out. A literal path resolves
//   from the directory of the file that holds the macro. include!(concat!(env!("OUT_DIR"), ...)) is build output: its
//   inputs are the build script's web files, which the first source already holds.
//
// names.rs and build.rs are not in the set: they name the files the binary reads, and the binary does not read them.
//
// Any input that cannot be read fails: the message names it, and nothing reaches stdout.
//
// Usage: node dev/improve/embedded-files.mjs <repo> <commit>...

import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const SCAN = path.join(path.dirname(fileURLToPath(import.meta.url)), 'rust-production-scan.mjs');
const NAMES = 'rust/crates/app/server/src/inline_js/names.rs';
const MAX_BUFFER = 512 * 1024 * 1024;
const INCLUDE_CALL = /\binclude(?:_str|_bytes)?!\s*\(/g;
const LITERAL_INCLUDE = /\binclude(?:_str|_bytes)?!\s*\(\s*"([^"\\]*)"\s*\)/g;
const SCAN_LINE = /^(.*?):(\d+):(.*)$/;

function git(repo, args) {
  return execFileSync('git', ['-C', repo, ...args], { maxBuffer: MAX_BUFFER, stdio: ['ignore', 'pipe', 'pipe'] });
}

// The blob paths at a commit, as a set.
function treeFiles(repo, commit) {
  const listing = git(repo, ['ls-tree', '-r', '--name-only', '-z', commit]).toString('utf8');
  return new Set(listing.split('\0').filter((name) => name !== ''));
}

// The names of the two lists in names.rs, COMPRESSED first.
function inlineNames(text, where) {
  const lists = new Map();
  for (const [, key, body] of text.matchAll(/pub const (COMPRESSED|PASS_THROUGH): &\[&str\] = &\[([\s\S]*?)\];/g)) {
    lists.set(key, [...body.matchAll(/"([^"]*)"/g)].map((match) => match[1]));
  }
  if (!lists.has('COMPRESSED') || !lists.has('PASS_THROUGH')) {
    throw new Error(`${where}: cannot read the COMPRESSED and PASS_THROUGH name lists`);
  }
  return [...lists.get('COMPRESSED'), ...lists.get('PASS_THROUGH')];
}

// The file that build.rs of charliebot-server embeds for one name.
function resolveWebName(name, files) {
  const packages = new Set();
  for (const file of files) {
    const match = /^web\/(?:features|backends)\/[^/]+\//.exec(file);
    if (match) packages.add(match[0].slice(0, -1));
  }
  const tiers = [
    [`web/templates/${name}`],
    [...packages].map((dir) => `${dir}/templates/${name}`),
    [`web/static/${name}`],
    [...packages].map((dir) => `${dir}/static/${name}`),
  ];
  for (const tier of tiers) {
    const holders = tier.filter((file) => files.has(file));
    if (holders.length > 1) {
      throw new Error(`${name} is held by two packages of one tree: ${holders.join(' and ')}`);
    }
    if (holders.length === 1) return holders[0];
  }
  throw new Error(`${name} is held by no tree under web/`);
}

// The Rust files that production code includes, from the production lines of the materialized rust/ tree.
function rustIncludes(scanOutput, scratch, files) {
  const embedded = new Set();
  for (const line of scanOutput.split('\n')) {
    if (line === '') continue;
    const match = SCAN_LINE.exec(line);
    if (!match) throw new Error(`the production scan printed a line of no known form: ${line}`);
    const [, absolute, lineNumber, text] = match;
    const calls = [...text.matchAll(INCLUDE_CALL)].length;
    if (calls === 0) continue;
    const relative = path.relative(scratch, absolute).split(path.sep).join('/');
    const literals = [...text.matchAll(LITERAL_INCLUDE)].map((match) => match[1]);
    if (literals.length < calls && !text.includes('env!("OUT_DIR")')) {
      throw new Error(`${relative}:${lineNumber}: an include whose path is not a string literal: ${text.trim()}`);
    }
    for (const literal of literals) {
      const target = path.posix.normalize(path.posix.join(path.posix.dirname(relative), literal));
      if (!files.has(target)) {
        throw new Error(`${relative}:${lineNumber}: the include of ${literal} names no file at this commit`);
      }
      embedded.add(target);
    }
  }
  return embedded;
}

// Materializes the commit's rust/ tree in a scratch directory, scans it and returns the production includes.
function rustFiles(repo, commit, files) {
  const scratch = mkdtempSync(path.join(os.tmpdir(), 'embedded-files-'));
  try {
    const archive = git(repo, ['archive', '--format=tar', commit, '--', 'rust']);
    execFileSync('tar', ['-x', '-C', scratch], {
      input: archive,
      maxBuffer: MAX_BUFFER,
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    // The scan reads the files that a git work tree tracks. The scratch tree becomes one whose index holds every
    // archived file: --force keeps a .gitignore that the archive carries from leaving one out.
    execFileSync('git', ['-C', scratch, 'init', '-q'], { stdio: ['ignore', 'pipe', 'pipe'] });
    execFileSync('git', ['-C', scratch, 'add', '--force', '--all', '--', 'rust'], {
      maxBuffer: MAX_BUFFER,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let output;
    try {
      output = execFileSync(process.execPath, [SCAN, path.join(scratch, 'rust')], {
        encoding: 'utf8',
        maxBuffer: MAX_BUFFER,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
    } catch (error) {
      throw new Error(`the production scan of ${commit} failed: ${String(error.stderr).trim()}`);
    }
    return rustIncludes(output, scratch, files);
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
}

// The embedded files of one commit.
function embeddedFiles(repo, commit) {
  const files = treeFiles(repo, commit);
  if (!files.has(NAMES)) {
    throw new Error(`${commit} holds no ${NAMES}, so the web files its server embeds cannot be read`);
  }
  const names = inlineNames(git(repo, ['show', `${commit}:${NAMES}`]).toString('utf8'), `${commit}:${NAMES}`);
  const embedded = new Set();
  for (const name of names) embedded.add(resolveWebName(name, files));
  for (const file of rustFiles(repo, commit, files)) embedded.add(file);
  return embedded;
}

function main(argv) {
  if (argv.length < 2) {
    throw new Error('usage: node dev/improve/embedded-files.mjs <repo> <commit>...');
  }
  const [repo, ...commits] = argv;
  const union = new Set();
  for (const commit of commits) {
    for (const file of embeddedFiles(repo, commit)) union.add(file);
  }
  process.stdout.write([...union].sort().map((file) => `${file}\n`).join(''));
}

try {
  main(process.argv.slice(2));
} catch (error) {
  process.stderr.write(`embedded-files: ${error.message}\n`);
  process.exit(1);
}

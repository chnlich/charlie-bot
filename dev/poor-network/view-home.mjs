#!/usr/bin/env node
// The rows a seed home's default "all" view declares. The home's manifest.json holds session_count, the sessions the
// generator wrote, and the mock-home check holds the home's session directories to that count. The view lists those
// sessions plus the bench's own BENCH_SESSIONS, which the bench creates on the trial's backend. The trial's cron tasks
// bind to a home session and add no row.
//
//   node view-home.mjs <seed home>   prints the declared row count; a home that declares none exits 2 and names it

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { BENCH_SESSIONS } from './profile.mjs';

export function declaredViewRows(home) {
  const file = path.join(home, 'manifest.json');
  let manifest;
  try {
    manifest = JSON.parse(fs.readFileSync(file, 'utf8'));
  } catch (error) {
    throw new Error(`cannot read the view declaration of ${home}: ${error.message}`, { cause: error });
  }
  if (!Number.isInteger(manifest.session_count) || manifest.session_count < 1) {
    throw new Error(`${file} declares no session_count, so the view of ${home} has no declared row count`);
  }
  return manifest.session_count + BENCH_SESSIONS;
}

// Throws unless the listed rows equal the count the home declares. Returns the declared count.
export function checkViewRows(listedRows, home) {
  const declared = declaredViewRows(home);
  if (listedRows !== declared) {
    throw new Error(
      `the default view holds ${listedRows} rows, not the ${declared} that the seed home ${home} declares`,
    );
  }
  return declared;
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  try {
    process.stdout.write(`${declaredViewRows(process.argv[2])}\n`);
  } catch (error) {
    console.error(`poor-network: ${error.message}`);
    process.exit(2);
  }
}

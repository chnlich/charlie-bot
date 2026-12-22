#!/usr/bin/env node
// The rows a seed home's default "all" view declares. The home's manifest.json holds session_count, the sessions the
// generator wrote, and the mock-home check holds the home's session directories to that count. The view lists those
// sessions plus the bench's own BENCH_SESSIONS, which the bench creates on the trial's backend. The trial's cron tasks
// bind to a home session and add no row. A server that creates the default CharlieBot Manager session at its start lists
// one row more, which is no session of the home (withoutServerManager).
//
//   node view-home.mjs <seed home>   prints the declared row count; a home that declares none exits 2 and names it

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { BENCH_SESSIONS } from './profile.mjs';

// The id of the server's default CharlieBot Manager session, the same on every host: default_manager_session_id in
// rust/crates/features/cron/src/default_manager.rs.
export const DEFAULT_MANAGER_ID = '5c8c312d-fd22-5991-8bc8-ed8fa419a76a';

function readManifest(home) {
  try {
    return JSON.parse(fs.readFileSync(path.join(home, 'manifest.json'), 'utf8'));
  } catch (error) {
    throw new Error(`cannot read the view declaration of ${home}: ${error.message}`, { cause: error });
  }
}

// The listed rows without the server's CharlieBot Manager session. A home whose manifest lists that session keeps it,
// as the mock-home check does (rust/crates/app/mock-home/src/check.rs).
export function withoutServerManager(rows, home) {
  if (readManifest(home).sessions.some((session) => session.id === DEFAULT_MANAGER_ID)) {
    return rows;
  }
  return rows.filter((row) => row.id !== DEFAULT_MANAGER_ID);
}

export function declaredViewRows(home) {
  const file = path.join(home, 'manifest.json');
  const manifest = readManifest(home);
  if (!Number.isInteger(manifest.session_count) || manifest.session_count < 1) {
    throw new Error(`${file} declares no session_count, so the view of ${home} has no declared row count`);
  }
  return manifest.session_count + BENCH_SESSIONS;
}

// Throws unless the listed rows, the server's manager aside, equal the count the home declares. Returns the declared
// count.
export function checkViewRows(rows, home) {
  const declared = declaredViewRows(home);
  const held = withoutServerManager(rows, home).length;
  if (held !== declared) {
    throw new Error(`the default view holds ${held} rows, not the ${declared} that the seed home ${home} declares`);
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

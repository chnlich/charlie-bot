// Prints the Chrome binary that chrome-binary.mjs resolves, for run.sh. A failure prints the error after run.sh's own
// prefix and exits 2, the status run.sh gives its precondition failures.

import { chromeBinary } from './chrome-binary.mjs';

try {
  process.stdout.write(`${chromeBinary()}\n`);
} catch (error) {
  process.stderr.write(`poor-network  ${error.message}\n`);
  process.exitCode = 2;
}

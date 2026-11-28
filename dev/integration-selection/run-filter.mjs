// The nextest filterset a Rust integration run uses for one selection: every selected test except the subprocess
// entries, which run only under their parent test.
export function runFilterset(selection) {
  return `(${selection}) and not test(/_subprocess_entry$/)`;
}

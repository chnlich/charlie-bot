// The name of the background rows' definition. background-rows.mjs stamps each row with it, and the report compares two
// background rows only when their names match. The name lives here, with no imports, because report.mjs reads it on
// every CLI run: background-rows.mjs loads the byte and worker records and, through them, the secret scan and the API
// client, and the CLI's run time is held under the 0.15 s unit gate.

// The definition revision of the three background rows: the install, the steady background and the pre-install.
export const BACKGROUND_ROWS_DEFINITION = 'install-split-r1';

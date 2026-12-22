---
name: google-sheets
description: This skill should be used when the user asks to read, create, or edit Google Sheets spreadsheets, or manage cell data through the Google Sheets API.
version: 1.1.0
---

# Google Sheets

Read, create, and edit Google Sheets through the Sheets API v4, with a selected Google account.

**Report each write.** Create, update, append to, and batch-update sheets directly, and state in the session reply or
report what each write changed. A write in the user's name that reaches other people follows External
System Writes in `prompts/master.md`.

## Configuration and Accounts

The shared credential configuration, the account choice, and re-authorization are defined once in the **google-oauth**
skill (Runtime Requests, Accounts, Add or Re-Authorize an Account). Send every request through `charliebot google
request`, and pass `--account <name>` for a non-default account.

Return the editor URL of a created sheet, `https://docs.google.com/spreadsheets/d/{spreadsheetId}/edit`.

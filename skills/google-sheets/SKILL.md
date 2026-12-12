---
name: google-sheets
description: This skill should be used when the user asks to read, create, or edit Google Sheets spreadsheets, or manage cell data through the Google Sheets API.
version: 1.1.0
---

# Google Sheets

Read, create, and edit Google Sheets through the Sheets API v4, with a selected Google account.

**Report each write.** Create, update, append to, and batch-update sheets directly, and state in the session reply or
report what each write changed and how to undo it. A write in the user's name that reaches other people follows External
System Writes in `prompts/master.md`.

## Configuration and Accounts

The shared credential configuration, the account choice, and re-authorization are defined once in the **google-oauth** skill (Runtime Requests, Accounts, Add or Re-Authorize an Account). Send every request through `charliebot google request`, and pass `--account <name>` for a non-default account.

## Operations

Base: `https://sheets.googleapis.com/v4/spreadsheets`.

- Create: `POST` with `{"properties":{"title": ...}}`. Return the editor URL `https://docs.google.com/spreadsheets/d/{spreadsheetId}/edit`.
- Metadata: `GET /{spreadsheetId}`. Sheet titles are at `sheets[].properties.title`.
- Read values: `GET /{spreadsheetId}/values/{range}`. `range` uses A1 notation, such as `Sheet1!A1:D10` or `Sheet1!A:A`. The response's `values` holds the rows.
- Write values: `PUT /{spreadsheetId}/values/{range}?valueInputOption=USER_ENTERED`, with `range`, `majorDimension` and `values` in the body. `USER_ENTERED` parses values as if typed into the UI, so numbers, dates, and formulas are interpreted. `RAW` stores literal strings.
- Append rows: `POST /{spreadsheetId}/values/{range}:append?valueInputOption=USER_ENTERED`. Rows go after the last row with data in the range, such as `Sheet1!A:B`.
- Structure and formatting: `POST /{spreadsheetId}:batchUpdate` with a `requests` array. Common request types: `addSheet`, `deleteSheet`, `updateSheetProperties`, `mergeCells`, `repeatCell`, `autoResizeDimensions`, `addConditionalFormatRule`.

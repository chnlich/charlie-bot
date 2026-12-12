---
name: google-docs
description: Use when the user asks to read, create, or edit Google Docs documents, or import a PPTX deck into Google Slides.
version: 1.1.0
---

# Google Docs

Read, create, and edit Google Docs using the Google Docs API with a selected Google account.

**Report each write.** Create, update, append to, and move documents directly, and state in the session reply or report
what each write changed and how to undo it. A write in the user's name that reaches other people follows External System
Writes in `prompts/master.md`.

## Configuration

The shared Google credential configuration is defined once in the **google-oauth** skill: `skills/google-oauth/SKILL.md`.
The `google` section can set `docs_default_folder_id` for the default account.

## API Reference

Send every Google API request through `charliebot google request`, which mints the account's access token inside its own
process. A JSON body goes in `--json`, and `--data-file <path>` reads the body from a file. The command prints the response
body and exits 0 for an HTTP 2xx answer; another status exits 1.

Choose the account by the **Accounts** section of the **google-oauth** skill. Pass `--account <name>` on every request,
and omit `--account` for the default account. When the refresh token is invalid or revoked, follow **Add or
Re-Authorize an Account** in the same skill.

### Create a Google Doc

`POST https://docs.googleapis.com/v1/documents` with `{"title": ...}`. The Docs API creates the document in the account's
root folder; it cannot place a document in a chosen folder. After a successful create, return the editor URL,
`https://docs.google.com/document/d/{documentId}/edit`.

### Read a Document

`GET https://docs.googleapis.com/v1/documents/{documentId}`. For plain text, walk `body.content[]`, then each
`paragraph.elements[]`, and concatenate the `textRun.content` values. Keep the paragraph breaks. Tables, headers, and
footnotes need their own walk.

### Write and Format Content

Use `POST https://docs.googleapis.com/v1/documents/{documentId}:batchUpdate` with an ordered `requests` array:
- `insertText` at a location index. A fresh empty document takes index `1`. To append, read the document and insert at the last body `endIndex - 1`.
- `updateParagraphStyle` (named style, such as `HEADING_1` or `NORMAL_TEXT`) and `updateTextStyle` (for example `bold`) on a range. Requests apply in order, so insert text before you style it.
- Set `fields` to the properties you change. Omitting `fields` clears the unset properties.
- Inserting N characters at index I occupies the range `[I, I+N)`.

### Folders

To create a document inside a folder, or to move one later, use the Drive API: create with `mimeType:
application/vnd.google-apps.document` and `parents: ["FOLDER_ID"]`, or move with `files.update(addParents, removeParents)`.
State each Drive placement in the report of the write. For another account, create the document in that account's Drive
root and state the location in that report.

## Import a PPTX as Google Slides

Upload a PPTX with conversion to Google Slides, then check these known effects:

- Conversion replaces fonts that Google does not host (Microsoft YaHei and Courier New are common casualties). Name Google
  Fonts families in the deck, for example Noto Sans SC for CJK text and Roboto Mono for code. Verify by exporting to PDF and
  listing the embedded fonts.
- Full-width punctuation directly followed by a Latin word is treated as unbreakable and wraps to the next line's start.
  Insert a plain space after the punctuation.
- Speaker notes survive the import.
- The PDF export takes each paragraph-end mark's font from that paragraph's `a:endParaRPr`, which overrides the theme or
  table default. Give every paragraph an `a:endParaRPr` with its last run's typeface and size.
- Assert at build time that every text box lies inside the slide. A box that crosses the slide edge keeps its unwrapped
  line, so the page clips text that a box-local line check passes.

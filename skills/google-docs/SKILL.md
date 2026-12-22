---
name: google-docs
description: Use when the user asks to read, create, or edit Google Docs documents, or import a PPTX deck into Google Slides.
version: 1.1.0
---

# Google Docs

Read, create, and edit Google Docs using the Google Docs API with a selected Google account.

**Report each write.** Create, update, append to, and move documents directly, and state in the session reply or report
what each write changed. A write in the user's name that reaches other people follows External System Writes in
`prompts/master.md`.

## Configuration

The shared Google credential configuration is defined once in the **google-oauth** skill:
`skills/google-oauth/SKILL.md`. The `google` section can set `docs_default_folder_id` for the default account.

## API

Send every request through `charliebot google request`, choosing the account by the **Accounts** section of the
**google-oauth** skill: pass `--account <name>`, omitted for the default account. When the refresh token is invalid,
follow **Add or Re-Authorize an Account** there.

- Return the editor URL of a created document, `https://docs.google.com/document/d/{documentId}/edit`.
- The Docs API creates a document only in the account's root folder. To place or move it, use the Drive API (`parents`
  with `mimeType: application/vnd.google-apps.document`, or `files.update`), and state the location in the report.

## Import a PPTX as Google Slides

Upload a PPTX with conversion, then check these known effects:

- Fonts that Google does not host are replaced: name Google Fonts families (Noto Sans SC for CJK, Roboto Mono for
  code), and verify the embedded fonts of a PDF export.
- Full-width punctuation directly followed by a Latin word does not wrap between them: insert a space.
- The PDF export takes each paragraph-end mark's font from `a:endParaRPr`, over the theme default: give every paragraph
  one with its last run's typeface and size.
- Assert at build time that every text box lies inside the slide: a box crossing the edge clips text that a box-local
  line check passes.

---
name: voice-notes
description: "Handle Slack voice notes and other audio messages: hear the clip natively when the model can, otherwise transcribe it through the online transcription backend."
---

# Voice Message Handling

A Slack voice note arrives as an empty-text message carrying one hosted `audio/m4a` file; download it with
`charliebot slack download <url_private_download> --output <path>`.

1. A conversation model that declares audio input hears the clip directly; take the deployment's declared modality over
   memory.
2. Otherwise run `charliebot voice transcribe <file>` (WAV, MP3, MP4/AAC, Ogg Vorbis or Opus, WebM Opus, raw 16 kHz
   mono s16 PCM; convert anything else). Use it rather than Slack's `files.info` transcript, which can take minutes.
   When it fails, report that and do not guess the words.

Voice content is PII: redact it before you quote it outside the thread.

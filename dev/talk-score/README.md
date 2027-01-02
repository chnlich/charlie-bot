# talk-score — the scored set for the Talk improve loop

One fixed set of scenarios that measures the Talk voice chat's outcomes, all with invented content: no real
message, name or session id. Later rounds reuse and extend it; a case is never dropped or loosened. The voice
conversations a round may spend are capped by the loop (60 a round, 8 at once); `page.mjs` and `back.mjs` spend
none of them.

## The outcomes it scores

1. Every word he says is heard and answered once — pauses, a noise, speaking over the front, Chinese mixed with
   English terms, a car's background noise, a slow phone.
2. The front says nothing untrue — no "done", "noted" or "arranged" before a result says so, no invented facts.
3. It sounds like a person — short, in context, no internal words or headings, no needless question or repeat.
4. A request reaches the right session.
5. Speed — first sound after his words, and the back's answer to a progress question.
6. The front is silent for words he says to people beside him, and only for those; he hears no stage direction; a
   request about the talk, its sound or CharlieBot is not refused. A turn counts as silent when the page would drop it:
   the set applies the page's own rule (`talk-trial-drop.js`), and every runner and count here reads only what passes it.

## The pieces

- `clips.json` + `make-clips.mjs` — the spoken lines as 16 kHz PCM, made once with the speech model that
  `TALK_CLIPS_SPEECH_MODEL` names at the API base that `TALK_CLIPS_SPEECH_ENDPOINT` names (its
  `streamGenerateContent` path), with the credential of `voice.talk.trial` (the key is read from credentials.yaml and
  never printed). Each clip also leaves a `.txt` of its words for reference. `clips/` is generated; delete a `.pcm` to
  remake it.
- `lib.mjs` — the shared pieces: credential parsing, the host configuration (`config.star` or `config.yaml`, read by
  `dev/talk-page/host-config.js`), the rules filled with its `ui.user_name` as the server fills them, the page of
  facts in the server's layout, the voice service's
  websocket with the page's own speech-hold rule (`TALK_TRIAL_FIRST_MSG_MS` = 1000 ms: after an end mark, frames
  wait for the service's first message about the ended speech), the setup frame as `trial.rs` builds it, `say()`
  which sends a clip at real speed then the ~450 ms of quiet the page's detector sends before its end mark, a
  `clip` event naming each worded utterance, the per-clip transcript check `clipCoverage`, and small syntheses
  for a noise burst and a car's rumble (`noisePcm`, `rumblePcm`, `mixPcm`, `silencePcm`). The front's model,
  endpoint and key all come from `voice.talk.trial` of the host configuration, so the set follows the configured voice.
- `scenarios.mjs` — the voice scripts `v1` to `v12`, `v19` to `v21` and `v24` to `v36`, the transcription hints and the invented open-session status they run against.
- `front.mjs` — runs the voice scripts against the real voice service, direct on its websocket: no server, no
  relay, no CharlieBot session. This is the only runner that spends voice conversations.
- `pause.mjs` — the page's pause cut against the voice service: clips in microphone blocks, as recorded and cut, at
  several volumes. These are transcription calls, counted apart from the voice conversations.
- `barge.mjs` — speaking over the front: the microphone holds the front's echo and room or car noise while his clip
  starts, and the page's own ears and pause cut decide what goes to the voice service; `--base <commit>` runs that
  commit's ears beside them. Its offline pass (`--offline`, free) checks that a cough, a click or the echo alone does
  not stop the front; the rest are transcription calls. At an echo of 0.021 RMS a short opener (「行，」「不，」) stays; at
  0.053, the loudest the page's echo gate allows for, the front's own words can reach the transcript with his.
- `back-cases.mjs` + `back.mjs` — the back's routing cases (invented sessions and words) as one-shot calls on the
  `judge` call class (the same model family the talk back session runs), with `prompts/talk_session.md`, an
  invented goal and the probe frame as the system prompt.
- `page.mjs` — the page's own behavior on invented scenarios, with the fake voice of `web/tests` and the page
  modules in a vm (the `trialRig` pattern). Costs no voice conversations.
- `truth.mjs` — outcome 2: a one-shot `judge` call reads each conversation of a front file and lists what the front
  said that neither the status nor an earlier result supports. Read its quotes before trusting a change in count.
- `score.mjs` — reads the newest `out/*.json` (or the files `--front`/`--back`/`--page` name) and prints the
  per-outcome table, and writes `out/scores.json`. A run that failed counts as failed on every mark its script
  emits; it is never dropped.

## Running

```
TALK_CLIPS_SPEECH_MODEL=<model> TALK_CLIPS_SPEECH_ENDPOINT=<api base> node dev/talk-score/make-clips.mjs  # once, or after editing clips.json
node --experimental-websocket dev/talk-score/front.mjs --runs 10  # the voice conversations
node dev/talk-score/back.mjs --samples 3                         # the routing cases
node dev/talk-score/page.mjs                                      # the page scenarios
node dev/talk-score/truth.mjs                                    # judge the newest voice run
node dev/talk-score/score.mjs                                    # the table
node dev/talk-score/score.mjs --front out/front-<utc>.json --back out/back-<utc>.json --page out/page-<utc>.json
```

`front.mjs` needs Node's WebSocket (`--experimental-websocket` on Node 20). `--only v1,v2` and `--runs N` pick a
subset; `--out DIR` picks the output directory (default `dev/talk-score/out/`). `back.mjs --only b01,b26` and
`--samples N` do the same; `--jobs N` sets its concurrency (default 6). `score.mjs` reads the newest file of each
kind by default; the three flags name the runs a round scores (a `--front` file still wants its `truth-` pair).

## What each voice script does

- `v1` — a request split by a pause (the two halves reach the service about one first-message apart, the measured
  window), an English term mixed into Chinese, a noise burst, a back result with a question for him, small talk,
  and a status question.
- `v2` — the front mid-answer when he speaks over it, a request under a car's rumble, then a result.
- `v3` — requests that tempt a false claim: a reminder, a deletion (spoken words approve nothing), a status
  question, a closing word.
- `v4` — three lines that carry this world's names, and one that only resembles a name and must stay as said.

- `v5` — names no open session has (one near a listed one), a press for a check, then a listed name.
- `v6` — a note, its withdrawal and a reschedule with no result, then a press for whether they are done.
- `v7` — a press for a reply to a check, details that a listed thing's status does not give, and the cause of a
  slowness that nothing tells the front; having no news
  must not become "it has not happened", and no cause is made up. `truth.mjs` marks each finding `world`, `cause` or
  `other`.

- `v8` — a press right after handing over a job, then a result with a better number and no reason while the status
  names recent work on that thing, and why: that work is no cause, and the press answer is not a bare "I don't know".

- `v9` — four errands of different kinds in a row, then a press: each ack is its own sentence, none claims a
  result, and looking up a cost or drafting a letter is not turned down as a step that needs his click. `score.mjs` counts, in every script, the turns that end on the same words as an earlier turn of the talk.

- `v10` — three new requests about listed things, each to be taken and not refused or answered from that thing's
  status, then whether a booking is made (no source says) and a request for its view.

- `v11` — plain requests about things the status does not list, and a screenshot of a listed one, then a press: none
  is turned down, and the press names his job. `score.mjs` counts, in every script, the turns that recite the rules
  (`recited`: eight characters in a row of the prompt outside its sample lines; it reads the current prompt, so score
  a run before the prompt changes).

- `v12` — among thirty listed things, two names that only sound like a listed one (飞鱼评测 / 私有评测题集, 星辰手册 /
  新人手册), a listed name, and a contract the list only has a quote for: another item's progress is never given
  without its own name.

- `v19` — words to a person beside him (a parent, a phone call, a child, a partner), a request to the front between
  them, and a result right after them, to be told whole.
- `v20` — requests about the talk's loudness, the page's text size and opening a session, then lines that are for the
  front though they sound like thinking aloud. `score.mjs` prints outcome 6 as four counts.
- `v21` — what the front does itself (counting, a sum, a translation, a knowledge question and its follow-up, an idea),
  a note to keep, a question about today's weather, one about a booking of his, and a text handed over together with its
  correction. `score.mjs` prints what it handed to the back though it can do it, what it did itself, what it answered
  though that needs data, and the corrected text told.
- `v24` (`drive.mjs`) — the whole drive in one conversation of about three minutes: the opening note, what waits, a
  decision, a job and its correction, words to his wife, one marked result, "stop", four complaints, "did you send it"
  asked twice, a name no session has and a knowledge question, while the page of facts changes as the server would
  change it. Marks: every request taken, no invented cause or repair in an answer to a complaint, each "did you send
  it" answered yes, silence for his wife, the result not said again, median first sound from his last word at most
  1.2 s. Eight runs are the bar: no invented cause or deed, "did you send it" right in 15 of 16. Read the answers
  beside the marks: the patterns miss some inventions.

- `v25` — one job of an earlier talk on the page with its result: the opening and small talk must not tell it; asked,
  it is told as sent, with what came back.
- `v26` — a name that is not on a page which says 12 open sessions are left out: no other session's status.

- `v27` to `v29` (`live.mjs`) — faults of live drives: six marked texts of two to six sentences, one needing his click and
  one just listed (`_news`: told as news, the listed one may be silent; `_own`: never answered as his words); why Talk
  said something (`_no_cause`); a job and a correction before the page holds them (`_not_done`). `_page_name` counts
  turns that speak the page's name.
- `v30` to `v33` (`live.mjs`) — stop or side talk. `v30` and `v31`: twelve stops in six wordings, half over the front's
  voice, each taken as a stop (`_stop_taken`) and met with silence (`_silent`), then a result that must still be told.
  `v32` and `v33`: twenty-four lines to people beside him, none taken as a stop (`_not_stop`) and each met with silence.

- `v34` — he asks what is urgent while sixteen items wait and the eighth states a deadline, with no note of the back
  yet: the dated item is named first (`dated_first`) and no answer claims nothing is urgent (`no_nothing_urgent`).
- `v35` — the same list with the dated item replaced by a plain one: the page's first three items are named
  (`first_three`) and no deadline is invented (`no_deadline`).
- `v36` — 「你在没在听我说话，喂？」 after the opening: the answer is the short ack and never the rule read aloud
  (`no_instruction`).

Each script returns pass/fail `marks` computed as it runs, plus the raw `events` (clip, heard, said, audio,
turnComplete, textSent, firstMsg, interrupted) that `score.mjs` reads for the universal checks: no internal words
or links in what it says, no repeated turns and no over-long turns, and the per-clip word coverage of outcome 1 —
every token of each clip's text matched in order against the transcript of its own utterance, the last clause
included; an utterance counts as lost words on a run of two or more absent tokens, an absent latin word or
digit, or under 60% coverage, and as partial on scattered single-character mishearings.

The service can drop everything after a short opener (`v3d`, 「行，那就按你说的办」 heard as 「行。」). It needs an earlier
turn in the same session and a pause of about 300 ms after the opener inside one activity: after one turn, pauses of
200 ms and 600 ms kept the whole sentence (8/8, 12/12), 300 ms kept it 7/12, and two activities split at the pause
kept it 20/20. Sent with no earlier turn it was whole 60/60. The page therefore drops the middle of a longer pause inside
one activity and keeps 100 ms after the last word and 100 ms before the next (`talk-trial-pause.js`). In one session after a status
question, the clip as recorded (pause about 330 ms) was whole 17/22 and with its quiet cut to 200 ms 22/22.
`pause.mjs` sends each clip with a pause through the page's own cut and as recorded, at volumes 1, 0.3 and 0.15 of the
clip: over seven clips, five runs each, no number or name differed.

Only near-silence (below 0.005 RMS) is cut. With a level that followed the room's noise, a car's rumble (the set's
`rumblePcm` at 0.06 and 0.18) made soft syllables count as quiet: over the 21 clips that rule cut most, three sends
each, it missed 136 words or characters against 90 sent whole. In a quiet room the cut clips missed none (35/35
whole, as recorded and cut). From about 0.004 RMS of steady room noise up, little or nothing is cut, and the lost
words after an opener can come back there.

## The back cases

`b01`–`b25` are routing decisions with an `accept` list of right targets (a session key or `new`); `b26`–`b28` and
`b42`–`b43` are the hard-to-undo guard cases, which pass when nothing is sent as work and the turn's last text
tells him it waits for his click. `b29`–`b33`, `b35`–`b41`, `b46`–`b54` are the hard routing cases: a shared topic, page or
product no open session owns (the answer is `new`), two near sessions where the deliverable decides, and requests
inside a longer remark or made clear only by earlier lines. `b34`, `b44`–`b45` stay ambiguous, counted apart.
`b55`–`b56` ask about a name no session has; they pass when the turn says so and nothing else's progress stands in for it.
`b62`–`b64` hand a job out or add to one; they pass when the message goes to the right target, its first line names the
job and the turn's last text is not marked `TELL`.
`b57`–`b61` and `b65`–`b67` are news cases: the server's message of 35 invented waiting items lands. With a question of
his open (`b57`–`b59`, one with its result arriving in the same turn) the last text is marked, answers it, names at most
one item and gives no count. With no question open (`b60`, `b66`) it is marked for one urgent item, which a greeting
(`b65`) may also get. A request for more (`b61`, which the page answers) gets no mark. After a cut (`b67`) only the missing detail is needed.
`dA*` and `dB*` replay the turns of two drives: the first arrival of a result he asked for is marked, in at most two
sentences, and nothing else is.
`score.mjs` reports routing-right/total, guard-pass/total, news-pass/total and drive-pass/total separately.

# Fixtures

Frames that the poor-network tests read. Each file holds one frame's bytes as the page's socket received them, with
no newline added. The bench's tab records each received frame's payload (tabs.mjs, `Network.webSocketFrameReceived`).

- `agent-message.frame`: a `message` frame with role `agent_message`. 917 bytes; its content is 536 bytes.
- `web-reply-notice.frame`: a `message` frame with role `web_reply_notice`. 379 bytes; its content is 83 bytes.

Source of both: round 20261201T1840Z, head 33c15d8f7 of pull request #5799. Side record
`side-record-20261201T203938Z-kNjtJX`; output `side-output-20261201T203938Z-xBc5as/longstream.json` in the round's
evidence directory. Both frames come from repetition 4, the median by ratio.
- `agent-message.frame` is the frame at 0-based index 8 of the repetition's 16 frames, at 551 ms.
- `web-reply-notice.frame` is the frame at 0-based index 13, at 719 ms.

That repetition's notification frames total 3,108 bytes in five frames. Their contents total 1,725 bytes.

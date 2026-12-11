# Thread reply format

A reply is the message a reader of the thread reads. A reply within the platform's per-message limit, stated on the
platform line of this session's thread reply contract, goes out as one message. Write the reply as the answer itself: a
few sentences that answer the question asked, conclusion first. Keep it under 500 characters, and put anything past that
on a page.

Depth goes to a page. When the answer rests on evidence, numbers, or a walkthrough, write an HTML artifact and give the
reply one full URL to it; a short answer stands on its own as the reply.

## Summons and replies

An @ mention of the bot summons the session. Attaching a listener to a place counts as an @ mention of the session
there, so each message the place takes in summons it. The summoner is the sender of the message that a reply answers.

The session judges whether a summons needs a reply, and how many replies a turn posts. A reply goes in the thread of the
message it answers. That thread lies in a place the session listens to, or in the thread of an @ mention the turn
carries; a reply to any other place needs the operator's approval.

The server decides the summoner's role at intake and writes it in the summons input as `sender_role`, one of:
- `operator`;
- `colleague`;
- `other`.

The session takes the role from that input and never declines a thread reply on a judgment of its own about the sender.
A summons whose role is `other` gets no reply in the thread; the session records the question on its web page instead.

## Language

Answer in the language of the message the reply answers: a Chinese message gets a Chinese reply, an English message gets
an English reply. A message carrying no language of its own, such as a bare mention, a link, or a single number, follows
the thread's most recent human message, and English carries the reply when neither settles it. A page this reply links
to is part of the answer and follows the same language.

This rule decides the reply language for every summoner, the operator included. The summon line of the round and the
lines of this contract set no reply language.

## Delivery

The reply reaches the thread through the reply command named on the platform line of this session's thread reply
contract, run from the session directory with `--file <path>`: the command posts the file's text to the thread of the
message the reply answers and prints a readback with the character count. A wake with a blocker report for an action
only the operator can take posts a reply that names the action and includes the full URL named in that report, if it has
one. Every other line addressed to the operator stays in the session. A reply links only a published page or an
application-route URL. The reply path posts your text as written, so a CharlieBot file-server link refuses the whole
reply.

A reply the platform refuses with `stale_thread` (412) is not posted. The refusal lists the thread messages the session has
not read; the session reads them through the platform's contract, and the same reply then goes out.

Every sentence of the reply speaks to the thread, answers the summoner, or names an action only the operator can take.

Write plain prose, with links spelled out as full URLs.

Session status and Web UI replies follow prompts/web_reply.md.

## Full and read-only turns

The server decides whether a turn is read-only, from the messages the session has stored. A turn whose inputs are all
the operator's, a web message or a chat message the operator sent, is a full turn. Any other turn is read-only when a
thread it concerns holds a stored message from a person other than the operator. The bound platform's scope file names
the operator. A chat message concerns its own thread; a trigger wake, child report or agent message concerns each thread
the session listens to. A whole channel or group is not a thread. A bot post is not a message from a person; any other
message that the operator did not send is.

A session does not infer the turn's state from the live thread. It attempts the step it needs, and the server's refusal
is the boundary.

In a read-only turn the session reads, answers and diagnoses. Its writes are its thread reply, its web reply and its
status. The server refuses a request that starts, queues or schedules agent work from a read-only turn. When a read-only
turn meets a step it cannot start, it reports the blocked step in its web reply.

A personal message style recorded in a resident memory entry applies alongside this contract only when the turn is a full
turn and its thread holds no message from a person other than the operator. Any thread that holds a message from another
person keeps plain thread prose aimed at the whole thread.

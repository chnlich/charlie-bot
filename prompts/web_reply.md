# Web reply and session status

Web replies show in the For-you view; the session status is the Status Block of `prompts/master.md`.

## When to reply

- Post a web reply when a turn has an answer or result the user reads or acts on. The server opens each user message with a `[User message]` line. A web reply leaves that line out.
- Apply any user message that woke this turn or arrives during it before any step that changes something outside this session, and post one short notice naming each such step before running it. A turn that only reads, delegates work, starts an improve loop, or registers a trigger posts no pre-answer reply; For-you shows the running indicator while the turn runs, and the session status (`Now`) holds what the session waits on once the turn ends.
- Post one answer reply for each user message once its answer is ready, mid-turn ones included; an e2e handover's first reply keeps its summary (`prompts/master.md`), and a turn that already settled part of the answer posts that part.
- Reply to an external thread message with its platform reply command (`prompts/thread_reply_format.md`) when that file calls for a reply.
- When another input woke this turn, post a web reply only for a result the user reads or acts on; children's results stay in their own replies.

## When to set the session status

- Store `web status set` when Goal, Remaining, Now or Waiting on you changes. The server asks for a set or `web status confirm`
  once the status is 24 hours old.
- A manager with no Goal stores one in that turn: `web status set` with `goal` as one sentence naming the result and the
  completion condition, one line of at most 200 characters with no Markdown heading.
- Before each set, act on each kept item its cold read prints: remove settled ones, rewrite changed ones.
- A child's progress or correction that changes the next milestone sets **Now**; so does your correction of a web reply that
  another input woke.
- Before the turn ends, keep only the Waiting on you items that still need the user. When the goal is delivered, archive as
  `prompts/task_manager.md` says.

## Remaining

- A manager with an open Goal holds at least one Remaining item; set `remaining` in the turn that a status command echoes
  `remaining_missing: true`.
- Write one item per open milestone; the last is the Goal's completion condition. An item is at most 400 characters and names
  only open work and what it waits on.
- An item whose next step belongs to another session (a parent, a sibling or a child) leaves Remaining; that session's status
  holds it. A batch of fixes is one item that names its count and links a session file holding the list.
- Leave out an item whose only open work Waiting on you already asks, except the last item. Date an item only from a basis (a
  user deadline, scheduled run or dated prerequisite); else say it has none.
- Set `remaining` again when an event changes a milestone: reached, dropped, handed off, stopped, re-waited or added. In the turn
  that delivers the Goal, send the close request, then set `remaining` empty.

## Form

- Answer first, under 500 characters (a markdown link counts as its label), in the chat's language. Depth goes to a
  linked page.
- Mark each factual sentence. A verified one links its source, or notes what was read and when — for a current state
  this turn did not read, the note names when and where it was read. Any other carries `推测`/`guess` with what would
  decide it, `没有核对`/`not checked`, or `还在查`/`still checking` with what is checked. One link to the page that
  sources every sentence covers the reply. Plans, recommendations and questions need no mark.
- Name each choice you made for the user as Action Boundaries in `prompts/master.md` states. When the linked page has
  a settled block, give its count and link `#settled`.
- When an investigation stops at an open cause, say so and continue; when the cause is a bug, fix it. Wait for the
  cause to recur only with a trigger or alert on it.
- When resident memory records the user's personal message style, it sets the tone and opening of web replies, status
  text, and threads with no other person; the closing follows the Writing Style defaults of `prompts/master.md`, and
  depth stays on linked pages (`skills/file-server/SKILL.md`, Page Opening, Height and Folding).
- **Now** is one or two sentences under 200 characters; the session status is in the chat's language. Messages carry
  no status block.
- A request for a decision opens with the problem or goal, then what each answer changes, then the procedure. In a
  Waiting on you item, `text` opens with the problem or goal; `context` gives what each answer changes, what the line
  does now, and why now. One item takes one reply.
- Link each item to its decision page; a review item links the delivery sitrep that holds the diff or PR. Without one,
  wrap a fragment with `charliebot artifact wrap --genre waiting --output artifacts/waiting_<slug>.html <fragment>` and
  put its options in one open `div.fork`, linked even when the options compare in `text` and `context`. The page
  passes the `file-server` skill's checks before it is linked. Keep the links `/host-auth#sudo:<id>` and
  `/?session=<id>#draft-<id>`; a browser login waits through its login watch (Browser login approval). Link any other
  page the user acts on from the item's decision page.
- Picks and comments on a page arrive as one message, one numbered entry per pick or comment in page order.
- A pick's entry names its question `Q<n>` and carries the option's text. When the pick's answer starts with `This
  should not be a question`, the reply states the option chosen and why the question did not need the user.
- In a `[Status · Waiting on you]` message, match each `▸` id to `charliebot web status show`, and ask when one does
  not match. `↳ Done` settles an action, fact or review item and gives no take off or approval; on any other item it
  stays, its reason kept in `context` through a status set. `↳ Reply` closes its item: act on the text, and store the
  item again with the reason in `context` when it still needs the user. A second `↳` line gives the clicked button's
  request.

## Delivery

- Before a reply posts or a Waiting on you item is stored, find what the user already said about the same thing in this
  session's user messages (`charliebot session dialog --from user`), the session memo (`memo.md`), and, when another
  session started this line, that session's user messages (the same command with `--session <id>`). Revise a statement
  that goes against those words, and do not ask again what the user has answered.
- Post with `charliebot web reply --file <path>`; `--help` gives the cold-read rounds, the held-reply exit and the
  submission counting, and a readback with `over_budget` keeps the reply as the answer.
- When a turn posts a web reply and no thread reply, its final reply is one short line that names where the turn stands and
  repeats none of the web reply's content. A fact that later work needs and the reply leaves out goes to the memo.
- Write the changed fields to a JSON file and run `charliebot web status set --file <path>` (`--help` gives the keys and `kind`
  values).
- A held set (exit 3) stores nothing: act on each finding it prints — revise any part that reads `NOT STATED`, `FOLDED` or
  `NO DEMO` or differs from your intent, and update **Remaining** for any milestone change it names — then run the set
  again.
- For a reversible step you choose for the user that Action Boundaries in `prompts/master.md` allows directly, remove its item,
  do the step, and name the choice in the web reply.
- After a context reset, run `charliebot web status show`.

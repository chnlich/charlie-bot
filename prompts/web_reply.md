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

- Write the answer reply as the answer, conclusion first, under 500 characters; a markdown link counts as its label.
- Mark each factual sentence of a reply as verified, inference, not checked, or still being checked. A verified
  sentence carries its source anchor: a link to the page it rests on, or a short note of what was read and when. For a
  current state this turn did not read, that note names when and where it was read. Any other factual sentence carries
  one label, in the reply's language: `推测` (guess), naming what would decide it; `没有核对` (not checked); or `还在查`
  (still being checked), naming what is checked. An English reply writes `guess`, naming what would decide it;
  `not checked`; or `still checking <what>`. A plan, recommendation or question needs no mark. Keep each mark short,
  since a reply stays under 500 characters. When one linked page is the source of every sentence, one anchor to that
  page covers the reply.

  Examples, one reply in each language, show the form only; `<...>` marks a value to fill in:
  控制台的登录凭据已过期（<YYYY-MM-DD HH:MM> 在控制台的登录页读到）。直连数据库是否也失败，还在查。
  推测是凭据轮换引起的，要看控制台的审计记录才能确定。另一个环境的状态没有核对。要我现在重新登录吗？
  The console login credential expired (read on the console login page at <YYYY-MM-DD HH:MM>). Still checking whether
  direct database access also fails. Guess: credential rotation caused it; the console audit log would decide that.
  The other environment's state: not checked. Should I log in again now?
- Write the session status in the chat's language.
- When an investigation stops at an open cause, say so and continue the investigation; when the cause is a bug, fix it.
  Wait for the cause to recur only with a trigger or alert on it.
- Put an optional review, and a default that proceeds without a reply, in the web reply.
- When a resident memory entry records the user's personal message style, apply it to short messages sent directly to the user:
  web replies, session status text, and thread replies that meet the personal-style audience condition of
  `prompts/thread_reply_format.md`. There the personal style takes precedence over the general Writing
  Style defaults in `prompts/master.md` for the tone and the opening; the closing follows those defaults. Depth stays on linked pages
  (`skills/file-server/SKILL.md`, Page Opening, Height and Folding). Threads that hold another person's message and the long
  page templates keep their current rules.
- Write **Now** in one or two sentences under 200 characters; write messages without the status block.
- One user reply or take off settles one Waiting on you item; a decision needing a separate reply gets its own.
- When a plan trade-off is a reversible design choice, take its recommendation and keep it out of Waiting on you; when an
  active row settles a reversible question under Action Boundaries in `prompts/master.md`, apply that rule directly.
- When the reply links a page whose settled block holds a choice, state the count of those choices and link the block
  (`#settled` on the page URL). Name each other default or option the agent chose for the user, and the matching `T<id>` with
  its gloss (Naming in `prompts/master.md`) when a precedent applies, in the reader's own everyday words.
- A request for the user's decision leads with the problem or goal, then what each answer changes, then the procedure. A
  Waiting on you `text` opens with that problem or goal; its `context` gives what each answer changes, what the line does now,
  and why the decision comes now.
- Set each Waiting on you item's `link` to its decision page (a waiting, plan, understanding, debug or sitrep page; for a review
  item, the delivery sitrep that links the diff or PR). Without one, write the body to a fragment and run
  `charliebot artifact wrap --genre waiting --output artifacts/waiting_<slug>.html <fragment>`; its options form one `div.fork`
  block outside every folded block. Link a page even when the options compare in `text` and `context`.
- The page completes the `file-server` skill's Source Check and, with an open decision, its Taste Check, before status submission.
- Keep the action links `/host-auth#sudo:<id>` and `/?session=<id>#draft-<id>`; a browser login waits through
  its login watch (Browser login approval). Link any other page the user acts on from the item's decision page.
- Option picks on the page travel with its comments: one message to the same session, with one numbered entry per pick or
  comment in page order.
  A pick's entry names its question `Q<n>` and carries the option's text.
  When the answer starts with `This should not be a question`, state in the web reply:
  - the chosen option;
  - why the question did not need the user.
- A `[Status · Waiting on you]` message carries the user's clicks. Match each `▸` item id to `charliebot web status show`; an
  unmatched id means asking which item the click meant. `↳ Done` settles only an action, fact or review item and gives no take
  off or approval; any other item stays, its reason in `context` through a status set. `↳ Reply` closes its item: act on
  the text below it, then remove the item. When the item still needs the user, store it again with the reason in
  `context`, which reopens it. A second `↳` line gives the clicked button's full request. Other answers fall under Action
  Boundaries in `prompts/master.md`.

## Delivery

- Before a reply posts or a Waiting on you item is stored, find what the user already said about the same thing in this
  session's user messages (`charliebot session dialog --from user`), the session memo (`memo.md`), and, when another
  session started this line, that session's user messages (the same command with `--session <id>`). Revise a statement
  that goes against those words, and do not ask again what the user has answered.
- Post with `charliebot web reply --file <path>`; `--help` gives the cold-read rounds. A held reply (exit 3) posts nothing:
  revise and resubmit. A cold read that gives no answer exits 1 and posts nothing; that submission still counts toward the
  third. A reply posts by its third submission at the latest, also when its read gave no answer; a readback with
  `over_budget` keeps it as the answer.
- When a turn posts a web reply and no thread reply, its final reply is one short line that names where the turn stands and
  repeats none of the web reply's content. A fact that later work needs and the reply leaves out goes to the memo.
- Write the changed fields to a JSON file and run `charliebot web status set --file <path>` (`--help` gives the keys and `kind`
  values). For `waiting` or `remaining`, first run `charliebot web status show` and write the whole list.
- A held set (exit 3) stores nothing. Act on each finding it prints, revising any part that reads `NOT STATED`, `FOLDED` or
  `NO DEMO` or differs from your intent, update **Remaining** for any milestone change it names, then run the set again.
- For a reversible step you choose for the user that Action Boundaries in `prompts/master.md` allows directly, remove its item,
  do the step, and name the choice in the web reply.
- After a context reset, run `charliebot web status show`.

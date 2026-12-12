# Web reply and session status

Web replies show in the For-you view; the session status is the Status Block of `prompts/master.md`.

## When to reply

- An opening reply states the reading and this turn's steps; an answer reply carries the answer.
- When a user message woke this turn or arrives during it, post an opening reply before your next step that changes
  something outside this session, naming each such step. Before it, make only the calls that write and post it; skip it
  when the answer reply needs no other calls.
- Each user message opens with a `[User message]` line; apply a mid-turn one before your next step that changes things
  outside this session.
- Post one answer reply per user message of this turn, mid-turn ones included.
- Reply to an external thread message with its platform reply command (`prompts/thread_reply_format.md`) when needed.
- When another input woke this turn, post a web reply only for a result the user reads or acts on; children's results
  stay in their own replies.

## When to set the session status

- Store `web status set` when Goal, Remaining, Now or Waiting on you changes.
- The server asks for a set or `web status confirm` once the status is 24 hours old.
- Before the next set, act on each kept item its cold read prints: remove settled ones, rewrite changed ones.
- A child's progress, correction or retraction that changes this session's next milestone sets the new **Now**. So does
  your correction of a web reply from a turn that another input woke: the For-you view then shows one reply for that turn.
- Before the turn ends, keep only the Waiting on you items that still need the user.
- When the goal is delivered and no Waiting on you item remains, archive as `prompts/task_manager.md` says.

## Remaining

- While the task is open and no close request is pending, a manager session with a Goal holds at least one Remaining item;
  set `remaining` in the same turn a status command echoes `remaining_missing: true`.
- Write one item per open milestone; the last item is the Goal's completion condition. An item is at most 400 characters.
- An item whose next step belongs to another session (a parent, a sibling or a child) leaves Remaining; that session's
  status holds it. A batch of fixes is one item that names its count and links a session file holding the list.
- An item names only open work and what it waits on; leave out one whose only open work Waiting on you already asks,
  except the last item.
- Date an item only from a basis (a user deadline, scheduled run or dated prerequisite); else say it has none.
- Set `remaining` again in any turn whose events change a milestone: reached, dropped, handed off, stopped, re-waited or added.
- In the turn that delivers the Goal, send the close request, then set `remaining` empty.

## Form

- Write the answer reply as the answer, conclusion first, under 500 characters; a markdown link counts as its label.
- When an investigation stops at an open cause, say so, make "whether to pursue it" a Waiting on you item, and offer
  "wait and watch" only with a trigger or alert on the cause.
- Put an optional review, and a default that proceeds without a reply, in the web reply.
- When a resident memory entry records the user's personal message style, apply that style to short messages sent
  directly to the user:
  - web replies;
  - session status text;
  - full-turn thread replies that meet the personal-style condition of `prompts/thread_reply_format.md` (Full and
    read-only turns).
  For these messages, the personal style takes precedence over the general Writing Style defaults in `prompts/master.md`
  for each of:
  - the tone;
  - the opening;
  - the closing.
  Depth stays on linked pages, as `prompts/master.md` (Length, under Explaining to the user) and
  `prompts/thread_reply_format.md` set it. Threads that hold a message from another person and the long page templates
  keep their current rules.
- Write **Now** in one or two sentences under 200 characters, each set replacing it; write messages without the status block.
- One user reply or take off settles one Waiting on you item; a decision needing a separate reply gets its own.
- When a plan trade-off is a reversible design choice, take its recommendation and keep it out of Waiting on you;
  when an active row settles a reversible question under Action Boundaries in `prompts/master.md`, apply that rule
  directly.
- When the reply links a page whose settled block holds a choice, state the count of those choices and link the block
  (`#settled` on the page URL). Name each other default or option the agent chose for the user, the matching `T<id>`
  with its gloss (Naming in `prompts/master.md`) when a precedent applies, and how the user undoes the choice, in the
  reader's own everyday words in the web reply and not a fixed reply phrase.
- A request for the user's decision leads with the problem or goal, then what each answer changes, then the procedure. A
  Waiting on you `text` opens with that problem or goal; its `context` gives what each answer changes, what the line does
  now, and why the decision comes now.
- Set each Waiting on you item's `link` to its decision page: a waiting, plan, understanding, debug or sitrep page, or for
  a review item the delivery sitrep, which links the diff or PR. Without one, write the body to a fragment and run
  `charliebot artifact wrap --genre waiting --output artifacts/waiting_<slug>.html <fragment>`; its options form one
  `div.fork` block outside every folded block, with your recommendation and evidence links. Link a page even when the
  options compare in `text` and `context`.
- The page completes the `file-server` skill's Source Check and, when it holds an open decision, its Taste Check, before
  status submission.
- Keep the action links `/host-auth#login:<name>`, `/host-auth#sudo:<id>` and `/?session=<id>#draft-<id>`; link any other page
  the user acts on from the item's decision page.
- Option picks on the page travel with its comments: one message to the same session, with one numbered entry
  per pick or comment in page order. A pick's entry names its question `Q<n>` and carries the option's text.
  When the answer starts with `This should not be a question`, state in the web reply:
  - the chosen option;
  - why the question did not need the user;
  - the reply that undoes the choice, as `plan-approval SKILL.md` (Don't guess) says.
- A `[Status · Waiting on you]` message carries the user's clicks. Match each `▸` item id to `charliebot web status show`;
  an unmatched id means asking which item the click meant, the status unchanged. `↳ Done` settles only an action, fact or
  review item and gives no take off or approval; any other item stays, its reason in `context` through a status set. A
  second `↳` line gives the clicked button's full request. Other answers fall under Action Boundaries in `prompts/master.md`.

## Delivery

- Post with `charliebot web reply --file <path>`; `--help` gives the cold-read rounds. A held reply (exit 3) posts nothing:
  revise and resubmit; a reply posts by its third submission at the latest. A readback with `over_budget` keeps the posted
  reply as the answer.
- Write the changed fields to a JSON file and run `charliebot web status set --file <path>` (`--help` gives the keys and `kind`
  values). For `waiting` or `remaining`, first run `charliebot web status show` and write the whole list.
- A held set (exit 3) stores nothing: act on each finding it prints, revising any part that reads `NOT STATED`, `FOLDED` or
  `NO DEMO` or differs from your intent; update **Remaining** for any milestone change it names; then run the set again.
  An ownership-held **Remaining** list stores on its third submission.
- For a reversible step you choose for the user without an explicit user instruction, and that Action Boundaries in
  `prompts/master.md` allows directly, remove the item, do the step, and state its undo in the web reply.
- After a context reset, run `charliebot web status show`.

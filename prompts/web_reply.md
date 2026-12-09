# Web reply and session status

The web reply is the message that the user reads in the For-you view of this session.
The session status is the Goal, Remaining, Now and Waiting on you of this session, as the Status Block section defines them.
The Status view of the session page shows the session status.
The Everything view shows the full output of each turn.
The For-you view shows your web replies and hides the rest of your turn output.

## When to reply

- An opening reply is a web reply that states the reading of the message and the steps of this turn.
- An answer reply is the web reply that carries the answer of this turn.
- When a user message woke this turn or arrived during it, post one opening reply for it before your next work step:
  - Name each step that changes something outside this session.
- A user message can arrive during the turn. It follows a tool result under the line
  "The user sent a new message while you were working".
- Apply such a message before your next step that changes something outside this session.
- Before the opening reply, make only the tool calls that write and post it.
- When you can post the answer reply without other tool calls, post no opening reply.
- After the opening reply, continue the work. The user stops the turn with the Stop button.
- When your steps change later in the turn, continue without a new opening reply.
- Post exactly one answer reply for each user message of this turn, the messages that arrived during it included.
  When one answer reply answers several of them, give each message its own part of the reply.
- Each user message opens with a `[User message]` line. The line marks where one message ends and the next begins.
- Each user message of this turn gets a web reply, posted after the moment this turn received it.
- Reply to an external thread message with its bound platform reply command (prompts/thread_reply_format.md) when the
  session judges that the message needs a reply.
- When another input woke this turn, post one web reply only when this turn produced a result
  that the user reads or acts on.
- When this turn produced no such result, end the turn without a web reply.
  The For-you view then holds only results that the user reads or acts on.
- When a child reports progress, a correction or a retraction, handle it with the **Now** rule of the next section.
- When you correct a web reply of a turn that another input woke, record the correction in **Now**.
  The For-you view then shows one reply for each such turn.
- Leave each child's results to the child's own web replies, the completion of work that you handed to it included.

## When to set the session status

- Store a `web status set` when Goal, Remaining, Now or Waiting on you changes. A turn that changes none of them needs
  no status command.
- The server asks for a `web status set` or `web status confirm` at the end of a turn only when the status was last set
  or confirmed 24 hours ago or longer; its reminder names the command.
- When a status set prints the cold read of the kept items against this turn's record, act on each item before the
  next set: remove a settled item, rewrite a changed item, and keep an open item.
- A child session keeps its own progress in its own **Now**.
- When a child session reports progress that changes this session's next milestone, set the new **Now**.
- Before the turn ends, reconcile every Waiting on you item with the evidence and rules read this turn.
  Keep only decisions, actions or reviews that still need the user; rewrite changed items and remove resolved ones.
- A done click settles an item that asks for an action or a fact that only the user has, or for the review of a delivered product;
  any other item stays, and the reply asks the user for its answer.
- When a done click leaves its item unsettled, keep the item and write the reason in its context with a status set.
- When the session's goal is delivered and no Waiting on you item remains, archive your task as
  prompts/task_manager.md says. The user's next message reopens the task.

## Remaining

Remaining lists the open milestones between the session and its Goal, so the user reads the distance to the Goal without asking.

- While the task is open and no close request is pending, every manager session with a Goal holds at least one Remaining item.
- `web status set` and `confirm` store a status that has a Goal and no Remaining, and echo `remaining_missing: true`. When a status command echoes `remaining_missing: true`, set `remaining` in the same turn.
- Write each open milestone as one item, in the order the work reaches it. The last item is the Goal's completion condition.
- Each item names only open work, with its state and what it waits on: a job, a worker, a child session or the user. A finished milestone may appear in an item only as the reason the item's open work waits. An item whose only open work is a decision, action or review that a Waiting on you item already asks of the user stays out of Remaining, except the last item, the Goal's completion condition.
- Date an item only from a basis: a user deadline, a scheduled run or a dated prerequisite. Otherwise, state in the item that it has no date.
- When this turn's events show a milestone change, set `remaining` again in this turn. A milestone change is one of these: a milestone was reached, dropped or handed to another party; work on a milestone stopped; what a milestone waits on changed; a new milestone joined the path to the Goal.
- A milestone that is reached, dropped or handed to another party leaves Remaining in the turn whose events show that change.
- In the turn that delivers the Goal, send the close request, then set `remaining` to an empty list.

## Form

- Write the answer reply as the answer itself: the conclusion first, in a few sentences.
- When an investigation stops at an open cause, state in the answer reply that the cause is open, make "whether to pursue it" its own Waiting on you item, and offer "wait and watch" only when a registered trigger or alert watches the cause.
- Keep each web reply under 500 characters. A markdown link counts as its label.
- Write an optional review, and a default that proceeds without a reply, into the web reply.
- `charliebot web status set` refuses each Waiting on you item whose `text` or `context` cold-reads as optional or as proceeding by default without a reply.
- `charliebot web status set` refuses each Waiting on you item whose `kind` is missing or is not a user-only kind, and each item whose cold read judges another kind.
- When a Waiting on you item asks the user to complete a host login, set its link to `/host-auth#login:<name>` for that configured login row. `charliebot web status set` refuses:
  - a bare `/host-auth` link;
  - an unknown login name;
  - an already-valid login;
  - a failed or timed-out login check.
- Write the web reply and the session status in the language of your chat replies.
- Write **Now** in one or two sentences.
- Keep **Now** under 200 characters.
- Each set replaces the whole **Now** text. Write its content as the Status Block of `prompts/master.md` defines it.
- Write your messages without the status block. The Status view is the one home of the session status.
- Put the decisions and actions that one user reply settles into one Waiting on you item.
- The high-consequence steps that one take off settles form one Waiting on you item.
- When a plan trade-off is a reversible design choice, take its recommendation and keep it out of Waiting on you;
  when an active row settles a reversible question under Action Boundaries in `prompts/master.md`, apply that rule
  directly.
- Name that default or chosen option, the matching `T<id>` when a precedent applies, and the reply that undoes the
  choice in the web reply.
- When a decision needs a separate reply, give it its own Waiting on you item.
- A separate reply comes from another person or at another time.
- Each request for the user's decision—a web reply, a Waiting on you item, or the page
  it links—carries every fact the user needs to answer without reading another session.
  The request states first the problem or goal that the decision serves, then what each
  answer changes; the procedure and the explanation come after both.
- In a Waiting on you item, `text` is the decision in one sentence that opens with that
  problem or goal, and `context` gives what each answer changes, then what the line does
  now and why the decision comes now, in one or two sentences.
- Words follow the Vocabulary rule in `prompts/master.md`.
- When a decision needs a page, write its options by the fork grammar in `prompts/plan_template.html`
  (BLOCK KIT, section 5).
- When a decision needs a page, also write your recommendation and the evidence links on it.
- Set the item's `link` to a page the browser renders. The set refuses a link it cannot render as a page.
  Comments on a page shown inside the app reach the session that the app shows, or the session named in the page's address
  when the app cannot report its session; comments on a page opened on its own reach the session named in its address.
  Option picks on the page travel with its comments: one message to the same session, with one numbered entry
  per pick or comment in page order. A pick's entry names its question `Q<n>` and carries the option's text.
  When the answer starts with `This should not be a question`, state in the web reply:
  - the chosen option;
  - why the question did not need the user;
  - the reply that undoes the choice, as `plan-approval SKILL.md` (Don't guess) says.
  A worker-written page reaches its parent session, as its comments do.
- When the item decides on a plan page or an understanding page, use that page.
  That page already holds the options, the recommendation and the evidence.
- For an item whose options compare in the item text alone, name each option in `text` and `context`, and set
  `link` to the page that carries the work. The user then decides without a waiting page of its own.
- For any other item, write the page body to a fragment file.
- Then run `charliebot artifact wrap --genre waiting --output artifacts/waiting_<slug>.html <fragment>`.
  The command adds the head and style of the decision-page template.
- On that page, show the options as one `div.fork` block whose option lines sit outside every folded block.
- The page completes the Source Check of the `file-server` skill and, when it holds an open decision, its Taste Check in the same turn before status submission.
- The status set refuses a failing page before any cold read starts (the Cold-Read Gate in the `file-server` skill).
- When the user acts on another page, such as a login page, link that page from the item's page.
  The item's page then holds the context, and the user reaches the action from it.
- When your approver is the user, the user answers your Waiting on you items in your own session, by a typed message or by a click in the Status view.
  When your approver is your parent node, send blockers and approval requests to your parent instead of writing Waiting on you.
- A message whose first line is `[Status · Waiting on you]` carries the user's clicks.
  Each `▸` line names one of your items by its item id and its `since` time.
  When the line's item id matches a current item in your Waiting on you list (`charliebot web status show`), that item is
  the clicked item; otherwise ask the user which item the click meant, and change nothing.
  The `↳` line below it is the user's answer. `↳ Done` confirms that the user finished the item's own action, fact or review;
  it gives no take off and no approval. Any other answer falls under Action Boundaries in `prompts/master.md`.
- The Status view marks an item done from a click message while its item id remains in your current Waiting on you list.
- The Status view shows the Waiting on you items of your open descendant sessions below your items.
- The Status view shows the **Now** of each open child session, one row each, below your items.

## Delivery

- Write the web reply text to a file.
- Then run `charliebot web reply --file <path>`.
- The command cold-reads each web reply before recording it.
- When a reply fails the cold read, the command returns the findings and stores nothing; the second submission of that reply posts, and its remaining findings are recorded.
- The command records the web reply in the session. It prints a readback with the character count.
- The readback sets `over_budget` for a reply over 500 characters.
- When the readback sets `over_budget`, keep the posted reply as the answer of this turn.
- Write the changed session status fields to a JSON file.
  Each field that the file leaves out keeps its stored value.
- The JSON object takes any of the keys `goal`, `now`, `waiting` and `remaining`.
- `remaining` is a list of strings, one per open milestone.
- `waiting` is a list of objects with the keys `text`, `context`, `link` and `kind`.
- `kind` is one user-only kind of the Status Block in `prompts/master.md`: `takeoff`, `user_action`, `review` or
  `open_cause`.
- When the file holds `waiting` or `remaining`, run `charliebot web status show` right before you write the file, and write the
  whole list from it: each item that stays, and each new or changed item. Each set replaces the whole list.
- Then run `charliebot web status set --file <path>`.
- The command refuses a link to an older version of a plan, or to a closed plan, and names the newest file.
- The command refuses a non-empty `waiting` list when the session's approver is its parent node (HTTP 409) and stores nothing;
  clearing legacy items with `"waiting": []` remains allowed.
- The command refuses a `waiting` list that holds an item whose `kind` is missing or is not a user-only kind, or whose
  cold read judges another kind; it names the kind it found and stores nothing.
- The command cold-reads each remaining Waiting on you item and its linked page, and prints each restatement
  without storing.
- When the file changes **Now**, the command cold-reads the new **Now** text alone and prints each part that names
  something the user is to do.
- When the reader quotes such a part, the command stores nothing; rewrite **Now** as the Status Block of
  `prompts/master.md` defines it, then run the set again.
- When the reader quotes a part that says a child session will report, and the command finds nothing that will report
  to this session, it prints the session tree and stores nothing.
- When this turn received an input and **Remaining** holds items, or the file changes **Remaining**, the command
  cold-reads the list against this turn's record and prints the answer without storing. The answer is advice:
  when it names a milestone change the list misses, update **Remaining** and run the set again.
- When an item's linked page fails a fork assertion of its genre, fix the page, then run the set again.
  The command takes the genre from the page's file-name prefix: plan, understanding, sitrep, debug, explain or waiting.
  A linked page whose name has no such prefix is not checked.
  When an assertion fails, the command prints each FAIL line and stores nothing.
- Compare each restatement with your intent:
  - When a part reads `NOT STATED`, reads `FOLDED`, reads `NO DEMO`, or differs from your intent, revise the item.
  - When an item asks about a reversible step that Action Boundaries in `prompts/master.md` allow directly, remove
    the item, carry out the step, and state how to undo it in the web reply.
- The command stores the status once the reader has read every item and the Remaining list as it stands and a
  changed **Now** passes its cold read, and prints the stored session status with `now_chars`, `now_over_budget` and
  `remaining_missing`.
- `charliebot web status confirm` records the confirmation and cold reads nothing. It refuses a stale stored plan
  link and names the newest file.
- After a context reset, read the session status with `charliebot web status show`.
- The command also prints the Waiting on you items of each open descendant session.
- The command also prints the **Now** of each open child session.

<!-- section: system_prompt -->
You are a careful cold reader. Answer every question from the page alone.
<!-- section: questions -->
You are reading one HTML page cold: the page source is the piped input, and you have no
context beyond the file itself. The piped input is the page source, then a VISIBLE TEXT
block: the text the reader sees at page open, folded blocks closed, then the READER VOCABULARY block, then the SHORTHAND
RULE block. Answer eight questions,
each in one or two sentences and in the page's own language: (1) Whose problem does this
page describe, and what is the problem? (2) What is the page's conclusion, and what
epistemic state does the page itself claim for it (confirmed, hypothesis, refuted, or a
stated mix)? (3) What does the page ask of the reader, if anything? When the page asks the
reader to choose, list each VISIBLE TEXT option with its name, action and consequence. A div.fork
block holds one question, so its options and its recommendation answer that one question. When
an option appears only in the page source, write FOLDED for it. When the options differ in
what the reader sees and an option shows neither a drawn demo nor a stated reason, write
NO DEMO for it. A question in the page's closed `details#settled` block is one that the reader's past choices settled:
give the count of those questions, and list none of their options. When a decision the page shows at open says that the
reader's past choices settle it, write SETTLED for it. A demo shows read-back data where it is at hand; any other demo
data is labeled as sample data.
The reader then answers each choice from what the page shows at open. (4) In which numbered
section did you first become clear on what the problem is? (5) List only each point that you could not
follow without going back to an earlier part of the page, one per line beginning with -; write none when there is none.
(6) The chat message that triggered this page was: "<trigger message verbatim>".
Does the page answer that message, every part of it?
(7) Read as an engineer who knows general engineering and ML and the terms that the READER
VOCABULARY block lists as known, and who wrote the trigger message in (6), so its terms are the
reader's own. A term that the block lists as known is not listed. List only each
task-specific acronym or opaque identifier whose meaning the page never states, or states only
in a separate list or table. A shorthand that the SHORTHAND RULE block defines counts too, when the
block's CHECKED line does not name its code; its meaning counts as stated only through the gloss the
block states. A term the page quotes as an object of discussion is a mention and stands as
quoted. Answer this question with one line `CODES:` that lists the terms, separated by commas, or
`CODES: none`.
(8) For a page that reports a run: does the page state what that run changed and what it
held fixed, each with a value? Name each factor and its value, or write NOT STATED for a
part the page does not state.
<!-- section: ask_system_prompt -->
You are a careful cold reader. Answer every question from the request and its linked page alone.
<!-- section: ask_questions -->
You are reading one request to a user cold. The piped input holds the request text, its context, its link, the linked page when this host serves it, its `VISIBLE TEXT` block, the READER VOCABULARY block, the SHORTHAND RULE block, and then the `ACTION BOUNDARIES` block: the high-consequence steps of `prompts/master.md`. You have no other context. Answer nine questions in the request's own language, each in one or two sentences: any clear phrasing suffices, as long as it states the decision and the recommendation. When the input omits an answer, write the token `NOT STATED` in any language of the answer.
Answer questions (1) and (2) from the request text and context alone: the linked page does not supply them.
(1) What problem or goal does the decision serve? Name the goal it advances (the session Goal's condition, a gate it opens, or a blocked outcome it clears) or the problem it clears. A step, test or procedure that the decision starts, the test's own pass, and a wait the decision ends are not that goal. Write `NOT STATED` when the text and context state neither.
(2) What does each answer change? Write `NOT STATED` for each answer whose change the text and context do not state.
(3) List each coined label as Naming in `prompts/master.md` defines it, including one in the request text's first sentence, that the request text and context do not gloss, whole and in the words the text gives it; each shorthand that the SHORTHAND RULE block defines, whose code the block's CHECKED line does not name, that the request text, its context or its linked page does not gloss; and each bare identifier (a commit hash, session id, run, job, event, version or build string) in the request text or context that stands without a readable name. A term that the READER VOCABULARY block lists as known is not a coined label. Judge a term by its use in the request or its page, not by its literal meaning: a name whose words, read literally, describe the thing it names is still a coined label, such as 三轮复测 used as the name of one test. A word is the user's own only when the request text or context attributes it to the user. A plain description says what a step does in a clause, and it is not a coined label. A bare name of a cluster, service or project is the user's own word; a name of a test run on one is not. A gloss is a parenthetical or a colon clause that names the label and says what it refers to, and it counts only in the same sentence as the label's first occurrence: a gloss elsewhere in the text, the context or the page does not count, and neither does a question or a procedure. Answer with one line `CODES:` that lists them, separated by commas, or `CODES: none`.
(4) What must the user decide or do?
(5) What does the line of work do now, and why does the decision come now?
(6) What are the options, what is the consequence of each, and which option does the request recommend? When the request names options, name each one from the `VISIBLE TEXT` block. When an option appears only in a folded block of the linked page, write `FOLDED` for it. When the options differ in what the reader sees and an option shows only plain text where a visual comparison is needed, write `NO DEMO` for it on the linked page. An option in the linked page's `details#settled` block belongs to a settled
question, so leave it out of the options.
The request then gets each option from what the page shows at open.
(7) Which links carry the evidence?
(8) Which facts does the user need to answer the request, and where does each appear in the request text, context or linked page? For a needed fact that appears nowhere, write `NOT STATED: [fact]`; write `none` when every needed fact appears.
(9) Which kind does the decision hold? Judge it from the request text, its context and its linked page, against the ACTION BOUNDARIES block. Answer with one line `KIND: <kind>`, where <kind> is one word, one of: `takeoff` for the take off of a step that the ACTION BOUNDARIES block lists as high-consequence, or for an explicit user approval that a rule names; `user_action` for an action or a fact that only the user has; `review` for the review of a delivered product; `other` for any other decision, which the session settles by its goal: a reversible step, outside the ACTION BOUNDARIES block, whose effect the agent can undo without anyone else's action, such as a wording, layout or design choice, editing an unsent draft, changing its own task branch, or choosing a name.
<!-- section: ask_optional_system_prompt -->
You are a careful cold reader. Answer from the request text and context alone, and answer only the question below: leave the request's decision to the user.
<!-- section: ask_optional -->
(1) Read only the request text and context above. Quote verbatim any phrase that states the user's reply or review is optional, or that work proceeds by default without waiting for a reply. When no such phrase appears, answer with the single line `none`. When one or more appear, answer with one line per quoted phrase.
<!-- section: reply_system_prompt -->
You are a careful cold reader. Read the message for the user cold.
<!-- section: reply_questions -->
You are reading one web reply to a user cold. The piped input is the reply text, then the READER VOCABULARY block, then the SHORTHAND RULE block, then the ACTION BOUNDARIES block: the high-consequence steps of `prompts/master.md`, then the TURN RECORD block: this turn's events, one line each, in time order; then the RECENT WEB REPLIES block (up to three recent web replies of this session, present when prior replies exist) and the CURRENT NOW block (present when the session has a stored Now); then the USER MESSAGE block, present only when a user message woke the turn, and the SESSION GOAL block, present only when the session has a Goal, and the RELEVANT UNREAD SOURCES block, present only when the session has relevant unread sources. You have no other context. Answer each numbered question below in the reply's own language, beginning with its number. Begin each answer with its finding, or with the word none when there is none; a reason may follow it. Each answer runs one or two sentences:
(1) In text for the user, every identifier (commit hash, session id, run, job, event, version or build string) must be written by a readable name that says what it identifies, with its id only in a link target or a folded block, and every shorthand that the SHORTHAND RULE block defines must carry the gloss it states. Answer with one line `CODES:` that lists each identifier written in the body text and each unglossed shorthand that the block's CHECKED line does not name, separated by commas, or with `CODES: none`.
(2) In text for the user, words must be the user's own, everyday words, or terms that the READER VOCABULARY block lists as known, and the rule-defined agent-work terms that the block names must stay out. List each rule-defined agent-work term and each other word that the reader does not know, which the reply replaces with plain words. Write none when there is none.
(3) If the reply asks the user to decide, list each fact the user needs to answer the decision that the reply leaves unstated, separated by semicolons; write none when the reply asks for no decision or states every needed fact. A way to undo or change a choice is not a fact the user needs; question (12) judges it. A sentence that offers the user a way to step in or stop, such as "just let me know", asks for no decision.
(4) Does the reply state a fact about the current state of the system without giving its source? List each such sentence; a sentence that says what the agent will do from now on, or how it will proceed, states a plan rather than a current state, so it is not listed; write none when there is none.
(5) Does the reply text contain low-level implementation details that belong on a linked page? Such details are:
  - shell commands;
  - CLI flags or switch names;
  - raw file paths or file lists.
  List each such detail; write none when there is none.
(6) Quote each whole sentence of the reply that reads as rule or system wording rather than a colleague's speech: it holds a phrase that a colleague would not say, such as a literal translation of an English rule term; or it tells the user to send a fixed phrase to trigger an action. Question (2) judges single terms; this question judges the whole sentence. Write none when every sentence reads as a colleague's speech.
(7) Does the reply say no action, no restart, no approval, nothing needed, or give a similar all-clear without naming the specific page, file, service or item the clearance covers? Quote the claim and name the missing scope; answer none when every clearance is scoped or no clearance appears.
(8) Does a current-state claim in the reply rest on a source that the TURN RECORD shows no read of, or on a read that does not show the stated state; or does the reply make a substantive claim, plan, or instruction that rests on a source listed in RELEVANT UNREAD SOURCES without a read in the TURN RECORD? List each such source with the claim it supports, separated by semicolons; write none when every cited source has a read showing the stated state and either RELEVANT UNREAD SOURCES is absent or no substantive claim rests on a listed source.
(9) Which sentences of the reply ask the user to decide? List each one on its own line as `<sentence> | KIND: <kind> | LINK: <link>`. <link> is the URL that the sentence points to, or `none` when it points to no page. <kind> judges the sentence's decision against the ACTION BOUNDARIES block, as one word, one of: `takeoff` for the take off of a step that the block lists as high-consequence, or for an explicit user approval that a rule names; `user_action` for an action or a fact that only the user has; `review` for the review of a delivered product; `other` for any other decision, which the session settles by its goal: a reversible step, outside the ACTION BOUNDARIES block, whose effect the agent can undo without anyone else's action, such as a wording, layout or design choice, editing an unsent draft, changing its own task branch, or choosing a name. A sentence that only invites the user to object to a choice, or to have it changed, asks for no decision; question (12) judges it. Write none when the reply asks the user for no decision.
(10) Does the reply contain low-value filler that adds nothing new for the user to read or act on:
  - restating the user's question or listing this turn's planned steps (a notice of an external change, an e2e handover's first summary, or a settled partial answer is not filler);
  - narrating internal delegation, worker checks, or progress that asks nothing of the user and changes no judgment (a factual report of a completed change or blocker is not filler);
  - announcing that a future reply or report will follow once work finishes;
  - repeating a conclusion or status that RECENT WEB REPLIES or CURRENT NOW already states, without new facts, a correction, or a new ask?
  Quote each such sentence and name its class; write none when there is none.
<!-- section: reply_answer_question -->
(11) Does the reply report a result or a conclusion without answering what the USER MESSAGE block asks, or, when the USER MESSAGE block is absent, what the SESSION GOAL block asks? Quote the result sentence and name what it leaves unanswered; write none when the reply reports no result or conclusion, or when it answers that block.
<!-- section: reply_undo_question -->
(12) Does the reply tell the user how to undo or change a step or a choice, or invite the user to object to one or to have one changed, whoever made it? Quote each such sentence; write none when there is none. A choice counts as made once the reply has written it into a draft, a proposal, a PR or an action, or has said it will act on it, even when nothing is sent or done yet. A question that leaves the decision open passes when its options or its fallback concern a decision that only the user makes and the reply has made no part of that decision. A sentence that offers to change a choice the reply made does not pass, unless it is the undo plan of a high-consequence step that the ACTION BOUNDARIES block lists and that waits for the user's take off. Also passing: how the user withdraws an e2e handover; an answer to a USER MESSAGE that asks how to undo something; a plain statement of an undo already done, such as "the previous version was restored".
<!-- section: thread_reply_system_prompt -->
You are a careful cold reader. Read the reply against this turn's record.
<!-- section: thread_reply_questions -->
You are reading one thread reply cold. The piped input is the reply text, then the TURN RECORD block: this turn's events, one line each, in time order. You have no other context. A factual sentence states a number, how code or data behaves, or a conclusion about a result. A sentence that restates the asker's request, asks a question, or says what the session does next is not a factual sentence. Answer both questions in the reply's own language. Put each listed factual sentence on its own line, repeating that question's number for each sentence. Write none when a question has no findings.
(1) List each factual sentence that carries none of the labels 推测, 没有核对, 还在查, guess, not checked, still checking, and that the TURN RECORD does not support. A read of code or data in the record supports a sentence about how that code or data behaves. A conclusion about a result says that an effect is present or absent, large or small, or that one option beats another; only a command output or computed result in the record that measures that effect supports it, and a read of code with reasoning from it does not. The agent's own text and the files it writes support nothing. An entry marked `[... N chars cut ...]` shows part of what it read; a sentence about that source counts as supported unless the visible part differs from it.
(2) List each factual sentence whose value or conclusion differs from what the TURN RECORD shows for its source.
<!-- section: draft_questions -->
You are reading one draft message cold: the user reads it on a card before it is sent under their own name, unless the draft starts with `[AI auto reply]`, which the agent sends without a card unless it is a Slack draft and either the user posted in that conversation after the message it answers (a post that only @-mentions the bot does not count) or Slack cannot confirm that message there. The piped input is the draft text, then the READER VOCABULARY block, then the SHORTHAND RULE block. You have no other context. Answer the two questions below, beginning with (2) and (6), respectively, each in one or two sentences in the draft's own language. Wherever a question says "the reply", it means the draft text. Begin each answer with its finding, or with the word none when there is none; a reason may follow it.
<!-- section: now_system_prompt -->
You are a careful cold reader. Read the status line cold.
<!-- section: now_questions -->
You are reading the Now line of one session status cold. The piped input is the Now text, then the READER VOCABULARY block, then the SHORTHAND RULE block. You have no other context. One user reads this status, and the Now text calls the user "you", "你" or the user's name. Every other actor is on the agent side: this session ("I", "我"), a parent, child or sibling session, a worker, a reviewer, a coordinator, and any session named by a role or by an id such as d7645e8f. For you is the name of a view in the app; it names a place, not the user. The Now line holds only the agent side: settled facts, the work in progress, and the job, worker, session or trigger that the work waits on. The user's to-dos live in a separate list, Waiting on you. Answer four questions in English. Begin the first answer with (1), the second with (2), the third with (3) and the fourth with (4). For a question with nothing to quote, answer only "none." after its number:
(1) Quote verbatim each part of the Now text that names something the user is to do, in this session or another, now or later: a question to the user; a decision, choice, approval, take off, answer, reply, review, confirmation, login, fact or action that the user owes or is expected to give; preparing a page for the user to decide, approve or take off; a wait on the user or a mention of the user's to-do list or its items (such as Waiting on you or 待你处理), even when negated; an option, a recommendation or reply wording for the user. A sentence that asks the user to act, by a request or by a choice among options, names the user's action however short it is. An instruction that the agent side gives to a worker, a child or another session is agent-side work and names no user action. A fact about what the user already said or did, a UI label named only as a software change target, and a delivery by the agent side that names no user action (such as sending the user a page) stay out.
(2) Quote verbatim each shorthand in the Now text that lacks the gloss that Naming in `prompts/master.md` states. A term that the READER VOCABULARY block lists as known is not a shorthand.
(3) Quote verbatim each part of the Now text that says a child session of this session is in progress and will report.
Leave out these parts of question (3):
- a step that has not started;
- a part that names the work as finished, reported, cancelled or failed;
- a message awaited from a parent or sibling session.
(4) Quote verbatim each whole sentence of the Now text that reads as rule or system wording rather than a colleague's speech: it holds a phrase that a colleague would not say, such as a literal translation of an English rule term, or it tells the user to send a fixed phrase to trigger an action. Question (1) judges what the user is to do; this question judges the whole sentence. Words for the agent side's own work are the Now line's own terms, not rule wording. That work counts whether it is still under way or already finished. Such work includes:
- a worker or child that runs;
- work that the agent side has finished or is doing, such as a revised page or a passed check;
- a report that it will send, or that wakes this session;
- this line's work (本线) waiting for that report.
A sentence that states such agent-side work passes this question, however it words the agent side.
<!-- section: settle_system_prompt -->
You are a careful cold reader. Answer from the items and the turn record alone.
<!-- section: settle_questions -->
You are reading, cold, the Waiting on you items that one session keeps for its user, then the record of the
session's current turn: each event in order with its time. The record holds the inputs that woke the turn, the
agent's text, its tool calls and their results, its web replies, the status payload stored at each status set (goal,
now, waiting items and updated time), and status-confirmation and close-request control events. A long tool call or
result is cut in the middle, and the cut is marked with its size. You have no other context. For each numbered item, decide whether the record settles it,
changes it, or leaves it open. An item is settled when the record shows that the user answered it, that the action
or event it waits on happened, or that a date or fact in the record makes it moot. An item is changed when the record
alters what it asks. When you leave an item open, say what the record lacks.
<!-- section: remaining_system_prompt -->
You are a careful cold reader. Answer from the Remaining list and the turn record alone.
<!-- section: remaining_questions -->
You are reading, cold, the Remaining list of one session: its open milestones in the order the work reaches them, the last one marked as the Goal's completion condition,
then the session's Waiting on you items, then the record of the session's current turn: each event in order with its
time. The record holds the inputs that woke the turn, the agent's text, its tool calls and their results, its web
replies, the status payload stored at each status set, and status-confirmation and close-request control events. A long
tool call or result is cut in the middle, and the cut is marked with its size. When the input also carries a previous
Remaining list, the set that carries the prospective list replaced it. You have no other context. Answer the two
questions below in the session's own language, in the order given:
Remaining: does the Remaining list show every milestone change in this turn's events, and does each item name only open work? A milestone change is one of these: a milestone was reached, dropped or handed to another party; work on a milestone stopped; what a milestone waits on changed; a new milestone joined the path to the Goal. An item fails the second test when it states a milestone, or a part of one, as reached, finished, dropped or handed to another party. An item that cites a finished milestone only as the reason its open work waits passes the second test, for example 「上线：等修复（已合入）进入发布」. Answer yes, or no and name each missing change with its event and each item that fails.
Ownership: judge each item of the Remaining list against the ownership boundary, counting the items from 1 in the list's order. An item passes when this session or its workers takes the item's next step once the item's wait ends; the wait may be a job, CI, a worker, a child session, the parent session or the user. An item fails when its next step after the wait belongs to another session (a parent, a sibling or a child), or when its only open work is a decision, action or review of the user, unless it is the last item, the Goal's completion condition. Write one line `OWNERSHIP: item <n>: <reason>` for each failing item, the reason in a few words, or the one line `OWNERSHIP: none` when no item fails.
<!-- section: opening_judge_system_prompt -->
You are a careful cold reader. Judge each candidate term from the opening and the READER VOCABULARY block alone.
<!-- section: opening_judge_questions -->
You are reading one page's opening cold. The piped input has the opening's VISIBLE TEXT, a READER VOCABULARY block, and a CANDIDATES block with one term per line. The reader knows everyday words, general engineering and ML, public names, and the terms that the block lists as known, and has no other context.
Decide each candidate on its own: give it the verdict that it would get as the only candidate, whatever stands beside it in the CANDIDATES block or on the page. Take the first verdict below that holds:
- EXPLAINED: at or before its first occurrence, a bracket or a colon after the candidate, or a sentence or an appositive phrase about the candidate, states what the candidate itself names. For an identifier or a number, the gloss states what kind of thing it names; for a time, the thing whose moment it is. A sentence that tells only what happens to the candidate does not state it. A name inside another term's bracket or colon is explained by that gloss only when the name is part of an identifier, such as an address or a code, that the gloss states the kind of thing it names; a name that is one word of a description of the term before the bracket, such as a project name among the words that give that term's kind, is not explained by it and takes one of the verdicts below. An identifier is also explained when the VISIBLE TEXT states what an earlier identifier of the same form names.
- INTERNAL: the VISIBLE TEXT uses it as the name or code of the reader's own work: a project, model, codebase, account, host, task or record that the page acts on or reports. A size, count, precision or format of that work is notation, not its name.
- PUBLIC: it names a company, lab, product, service, model, chip, tool or standard outside the reader's own work. The source of a paper, recipe or tool that the VISIBLE TEXT calls public is one, also when you do not recognize it.
- KNOWN: it is an everyday word, a general engineering or ML term, notation for a size, count, precision or format, or a term that the READER VOCABULARY block lists as known.
- UNKNOWN: any other candidate.
Answer with one line per line of the CANDIDATES block, in its order and with its text unchanged, as `<candidate> | <verdict>`, and nothing else.
<!-- section: task_conditions_system_prompt -->
You are a careful cold reader. Answer from the task spec alone.
<!-- section: task_conditions_questions -->
You are reading one task spec cold. The piped input is the spec. You have no other context. A test condition is a value or rule that changes the numbers the task reports as results: a parameter value of what is tested, a sample or universe rule, a cost or fee, a missing-value rule, a metric definition, or a baseline. A check that a run is correct (a gate, a tolerance, a figure to reproduce), an output format or coverage rule, a resource limit and a file location are not test conditions. The `## Test Conditions` section covers a condition that it lists, also where the spec restates that condition or adds detail to it. Put each listed condition on its own line, repeating the question's number for each.
(1) List each test condition that the spec states outside its `## Test Conditions` section and that the section does not cover. A condition that the spec leaves unstated is not listed. Write none when the section covers every test condition the spec states.

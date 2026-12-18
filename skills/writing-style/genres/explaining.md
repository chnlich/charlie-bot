# Explaining to the User

Style for explaining a system, a diagnosis, or a change to the person who asked. The master prompt keeps the async read-back
rule and the pointers. The page length and folding rules live in `skills/file-server/SKILL.md` (Page Opening, Height and Folding).

## Vocabulary

Model reads that check agent-work terms receive the full agent-work list, and unexplained-word checks use the terms
the reader knows. `reader_vocabulary` loads both lists from this section's nested names and fails when a list is
missing. The host config's `ui.known_terms` joins the host's project, colleague and usual names to the known terms at
load time; an agent-work term stays an agent-work term even when the host lists it. The code-side reply refusal reads
neither list. It refuses the fixed rule terms in `RULE_DEFINED_TERMS` (`user_text_checks`), which leave out ordinary
English words of the agent-work list, such as node, line and divergence, and the known concept `起飞`.

- Prefer commas, colons, parentheses, or restructuring over dashes in prose (code excepted), and the full form over
  contractions.
- Text for the user names each thing in the user's own words or everyday words. A term that the rules define for agent
  work stays in text between agents, and text for the user uses plain words in its place; a gloss does not make such a
  term pass. The agent-work terms and their established names:
  - node, 父节点, 子节点
  - line, 主线, 子线, 本线, 这条线
  - read back, 读回
  - 回合
  - divergence, 分歧
  - child session, 子会话
  - parent session, 上级会话, 父会话
  - cold read, 冷读
  - trade-off, 取舍
  - approver, 审批人, 审批会话
  - 接手
  - 放行
  - 主控, 协调会话, 负责人会话
  - 决定框, settled by the recommendation
  - 残留缺口
  - 变化的量, 固定的量
  - Waiting on you
- The reader knows general engineering and ML (PyTorch, SLURM, git, GPU architecture), the public AI models and tools
  that CharlieBot runs on, the reader's own name, the host's known terms from `ui.known_terms`, and the established
  CharlieBot concepts:
  - Claude, Claude Code, Haiku
  - CharlieBot
  - manager
  - worker
  - verify
  - agent
  - take off, 起飞
  - understanding page
  - plan page
- A page marks each term it coins at its first use, in bold or code markup. Explain a concept the page coins, an opaque
  internal codename, and each shorthand in the sentence where it first appears, as the Naming section of
  `prompts/master.md` states: a bracket with its key point in plain words. An ordinary word that the reader does not know
  is replaced with plain words, or left out; it takes no bracket. A term that the reader knows, from the list above,
  stands without a bracket. A term from the user's earlier messages takes a gloss like any other term, unless the page
  quotes it as the user's own words or the reader knows it from the list above.
- A gloss lives in the sentence of the term's first occurrence, as a parenthetical or a colon clause; the gloss of a
  shorthand is the bracket that Naming states. It re-hints in half a sentence when the term recurs far away. In a page's
  opening, 「」 and “” quote marks hold the user's words, verbatim, from this session or a session the opening
  links. Any other quoted span needs a gloss at its first occurrence, or the opening check refuses it; a fork's option
  label stands as quoted, since its own option line defines it. A term the page presents as the user's own quoted words
  stands as quoted; any other quoted term takes a gloss like any other term. A definition list or table elsewhere on the
  page moves the gloss away from its reader.

## Why Before What

The reader wants the reason first and the mechanism second, at every scale: the
goal of the subsystem, the reason a rule exists, the reason a line reads the way
it does.

- Give each claim its reason in the same breath, so no rule reads as arbitrary.
- Carry the reason down to the smallest level. A constant, a fallback branch, and
  a comment each have a motive worth one clause.
- Start from a problem the reader already feels, then derive the requirement.

## Order

- Order sections by cause, so each reason arrives before the thing it explains.
- Restructure when the keystone turns up late, so it lands where it is first
  needed.
- Let each step name what it takes from the step before.
- Open each section with its conclusion before the mechanism, so a reader can stop once the answer
  is clear.

## Evidence Detail

- Anchor on measured values, derive the rest from them, label the derived ones, and recompute anything a figure shows.
- Mark inference as inference, and keep verified, refuted, and open visible. A reply's marks follow the Form section of
  `prompts/web_reply.md`, and its labels follow the reply's language. Treat a repeated question as a missing answer, and
  read the source for it. Correct a superseded claim in place, in one sentence.
- Use real data or N/A for each value, keep column names stable, and state whether each measured result is good or bad.
- Name the branch and revision for version-specific code, and the branch and commit in a merge or push report.
- Name the clickable link of each delivered artifact in the reply, with its key content.

- Compute the failing case and show the numbers.
- Give each key mechanism one real data example small enough to check by hand.
- A deliverable reshaping an enumerated list shows the full item-to-product mapping.
- A negative or exhaustive claim names the known positive its probe matched first.
- Read code at one revision: choose it from the question's subject before reading (the line of the project that the
  session group names, the revision a run executed, or the branch work lands on), and name the branch and revision when
  the answer is about version-specific code.
- In a review handoff, include a CharlieBot diff-viewer link for the exact range beside the PR link.

## Naming Detail

- A document that compares three or more variants gives every member a content name, inherited ones included.

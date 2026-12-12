# Explaining to the User

Style for explaining a system, a diagnosis, or a change to the person who asked. The master prompt keeps the
vocabulary rule, the evidence core, and the pointers. The page length and folding rules live in
`skills/file-server/SKILL.md` (Page Opening, Height and Folding).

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

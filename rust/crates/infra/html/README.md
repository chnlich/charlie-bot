# `charliebot-html`

The HTML tokenizer, the character references and the page-structure rules that artifact checks and page reads build on.
[lib.rs](src/lib.rs) lists the exports.

`folds_at_open` decides whether an element is folded when a page opens. The artifact check and the cold-read
visible-text extract both call it, so they agree on what a reader sees first; change the rule there, not in a caller.

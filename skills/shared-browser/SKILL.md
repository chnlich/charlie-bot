---
name: shared-browser
description: Use when a website task needs a real browser with the user's own presence, such as a site's sign-in, payment
  or bot check, or when a site refuses the server's browser. `charliebot browser` works in the Chrome window that the
  user's computer shares with the agent.
---

# Shared browser

`charliebot browser --help` lists the verbs and the words that end a wait. The user adds this server to the extension
from the "Connect Chrome" page (`/browser/connect`); on `OFFLINE`, ask the user to check that Chrome and the extension
run.

- Hand the user only the step that needs them in person, such as a sign-in or a code, and do the rest yourself. The `ask`
  text says what to do on the page.
- A payment, a submission and a message to others keep their own approval: get it before the click that commits it.
- Let each site's checks see the browser as it is. A site that refuses the agent is a finding to report.

The ending words ask this of you:

- `LOOK`: take a `shot` and see where the page is; run `wait` again when the user is not finished.
- `CLOSED`: `open` the address again and look, since the user may have finished.
- `STOPPED`: the user stopped the agents. Report it and leave the browser alone until the user says to go on.
- `OFFLINE` and `TIME_LIMIT`: tell the user what waits for them, and go on when they are back.

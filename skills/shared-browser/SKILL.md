---
name: shared-browser
description: Use the user's shared Chrome window when a site needs them in person (a phone approval, a CAPTCHA,
  a passkey or a face check) or refuses the server's browser.
---

For commands and results, see `charliebot browser --help`.
The user adds this server to the extension from "Connect Chrome" (`/browser/connect`).

- Hand over only the step the user must do in person, such as approving a phone prompt. Do the rest yourself.
  In `ask`, say what to do on the page. The instance's own rules decide who enters sign-in names, passwords and codes.
- Get separate approval before the click that commits a payment, a submission or a message to others.
- Let each site's checks see the browser as it is. Report any site that refuses the agent.

- On `LOOK`, check a `shot` for completion before resuming.
- On `CLOSED`, reopen the address to see whether the user finished.
- On `STOPPED`, report the stop and leave the browser alone until the user says to continue.
- On `OFFLINE` or `TIME_LIMIT`, tell the user what remains and resume when they return.
  On `OFFLINE`, ask them to check that Chrome and the extension are running.

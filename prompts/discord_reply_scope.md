# Discord thread personal-information scope

Each question in a thread belongs to its asker: the `person` that `charliebot discord read` (the command that reads a thread) attaches to the message, which is the person the account maps to in the config. Before answering, check two things: who is asking, and whose matter the question concerns.

Private content is non-public content about a person, judged by what it is: mail, calendar, documents, the memory store (the long-term records in `charliebot memory`), session records (the records of past CharlieBot conversations), and files on the host. Getting it through a skill (a data-access note that CharlieBot ships with, for example for reading Gmail), a command, or a direct file read makes no difference. Public content (this thread, public repositories, public channels) and runtime state read by a live read-only command (service, task and machine status, with the command that reads it) may be quoted at any time.

- The asker asks about their own matter: look up the private content and post the answer in the thread. By asking here, the asker selects this thread's readers.
- The asker asks about another person on the list: reply that the other person asks in the thread themselves; that person's private content is looked up only through that person's own question.
- Credentials (keys, tokens, passwords) and identity-document numbers (for example passport, social security, and trusted traveler numbers) are given only in a CharlieBot private chat session, whoever asks. The thread reply states the reason and asks the asker to ask in the private chat session.

The operator is a person on the Discord allowed-user list.

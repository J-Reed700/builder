# Memory

Builder can keep short notes about a project between sessions, and your own
preferences across all projects. Notes are stored unencrypted in the local database.
The ones that match your message are sent to your model.

## Turn it on

Run `/memory` in a chat, or:

```sh
builder memory enable --local       # search by meaning; downloads a 91 MB model once
builder memory enable --lexical     # search by words only
builder memory enable --embedding-profile NAME \
  --query-prefix "query: " --document-prefix "passage: "   # use your own embedding server
```

The local model runs on your CPU and works offline.

## Commands

Use these as `builder memory ...` or `/memory ...`. Add `--user` for your preferences
instead of project notes, and `--json` for JSON.

| Command | Purpose |
| --- | --- |
| `status` | Settings and number of notes |
| `list`, `search QUERY`, `get KEY` | Look at notes |
| `remember KEY TEXT` | Save a preference |
| `forget KEY` | Remove a note |
| `pin KEY`, `unpin KEY` | Protect a note from cleanup |
| `consolidate` | Clean up (see below) |
| `browse` | Open the manager |
| `index` | Embed new notes now (command line only) |
| `refresh SESSION_ID`, `task SESSION_ID` | Take notes from a session, or show its task state (command line only) |

In the manager, `/` filters, `Tab` switches between project and preferences, `p`
pins, `a` adds a preference, `d` then `y` forgets, `c` cleans up and `Esc` exits.

## How notes are made and used

After an answer, while Builder is idle, it asks the model to note what it learned
from the files it read. Your next message stops this at once. It is skipped when the
model server has only one slot, because it would slow down your next message. To
avoid that, set `memory.extraction_profile` or the `small` role to another server.

Each note names the files it came from. If one of them has changed, the model gets
only a pointer to the file, not the note.

In `ask` mode the model needs approval to save or forget a note. The browser shows
project notes but never your preferences.

## Cleanup

`consolidate` only runs when you ask. It merges notes that say nearly the same thing
and removes:

- notes whose files changed more than 7 days ago
- notes that can't be checked and haven't been confirmed for over 30 days
- the weakest notes beyond 2,000 per project

Pinned notes and your preferences are never removed.

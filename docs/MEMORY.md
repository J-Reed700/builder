# Memory

Buildog can keep short notes about a project between sessions, and your own
preferences across all projects. Notes are stored unencrypted in the local database.
The ones that match your message are sent to your model.

## Turn it on

Run `/memory` in a chat, or:

```sh
buildog memory enable --local       # search by meaning; downloads a 91 MB model once
buildog memory enable --lexical     # search by words only
buildog memory enable --embedding-profile NAME \
  --query-prefix "query: " --document-prefix "passage: "   # use your own embedding server
```

The local model runs on your CPU and works offline.

## Commands

Use these as `buildog memory ...` or `/memory ...`. Add `--user` for your preferences
instead of project notes, and `--json` for JSON. `remember` always saves a preference.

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

After an answer, while Buildog is idle, it asks the model to note what it learned
from the files it read. Your next message stops this at once. It is skipped when the
model server has only one slot, because it would slow down your next message. To
avoid that, set `memory.extraction_profile` or the `small` role to another server.

Each note names the files it came from. If one of them has changed, the model gets
only a pointer to the file, not the note.

In `ask` mode the model needs approval to save or forget a note. The browser shows
project notes but never your preferences.

## Cleanup

`consolidate` (the **Consolidate** button in the browser and desktop app) only runs
when you ask, and doesn't use a model. It merges notes that say nearly the same thing
and removes:

- notes whose files last changed 7 or more days ago
- notes that can't be checked and haven't been confirmed for over 30 days
- the weakest notes beyond 2,000 per project

Pinned notes, your preferences and your corrections are never removed.

The browser and desktop app tag a note `stale` as soon as its file changes, or when it
can't be checked. Cleanup keeps it until the times above, and the result says how many
stale notes stayed and why.

To remove them without waiting, use **Remove stale notes** next to **Consolidate**. It
asks first, because removed notes can't be restored. It checks every note again and
removes those whose file changed or was deleted, whose chat turn was undone, or that
name no source. It keeps:

- pinned notes and your corrections
- notes whose file can't be read right now, or whose folder is missing or empty, since
  that may be a drive that isn't connected

Your preferences aren't project notes, so it never touches them. To remove a single
note, use **Forget**.

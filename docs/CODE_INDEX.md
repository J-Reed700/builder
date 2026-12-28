# Code index

Builder indexes each checkout so the model can find code with `code_search` instead
of listing and reading files. The index updates while Builder is idle and before
each search. It lives in its own database, so a damaged index never affects your
sessions.

Before a result is returned, its file is checked against the index. Results from
files that have changed are left out.

## How results are ranked

A search combines:

- exact matches on symbols and paths
- full-text search
- references between symbols (Rust, Python, JavaScript, TypeScript, Go and Java)
- recent Git commits that touched the file
- similar meaning, if [memory](MEMORY.md) embeddings are on

If nothing matches well enough, it returns nothing. A new message can also get up to
four files of context automatically.

References are matched by name, not resolved by a compiler. Use the `lsp` tool when
that matters.

## Settings

Change these in `/settings`, or with `builder config pipeline set KEY=VALUE`.

| Setting | Default | Meaning |
| --- | ---: | --- |
| `code_index` | on | Index and `code_search` |
| `code_index_background` | on | Update while idle |
| `code_index_watch` | on | Watch for file changes |
| `code_index_auto_context` | on | Add matching code to new messages |
| `code_index_semantic` | on | Search by meaning (needs memory embeddings) |
| `code_history` | on | Use Git history for ranking |
| `code_index_telemetry` | on | Keep local search statistics, without source code |
| `code_search_results` | 10 | Most results returned |
| `code_index_chunks_per_file` | 2 | Most results from one file |
| `code_index_auto_files` | 4 | Most files added to a new message |
| `code_index_min_similarity_percent` | 25 | Least similarity for matches by meaning |
| `code_index_refresh_secs` | 30 | Time between full scans |
| `code_index_debounce_ms` | 500 | Wait after a file change |
| `code_history_commits` | 500 | Commits to look at |
| `code_history_timeout_secs` | 5 | Time limit for reading Git history |

`/settings` also has limits on file count and size, and on how many candidates each
kind of match contributes. Files over the limits are skipped, and `/status` says so.

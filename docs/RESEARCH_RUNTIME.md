# Research tool

`research` helps the model work through a harder problem: set criteria, record what it
saw in the code, test an idea in a copy of the project, and prove the result. The
model decides when to use it. You don't need to do anything.

Once the model has recorded a plan with criteria, it can't simply declare the task
done. It has to finish as `verified`, `unverified` or `blocked`. `verified` needs a
passing check for every criterion, run against the current files, and a second model
call agreeing that the checks cover the criteria.

## Operations

| Operation | Purpose |
| --- | --- |
| `plan` | Set the criteria for this task |
| `observe` | Record a file, part of a JSON file or a piece of text |
| `symbols`, `semantic` | Find symbols, or ask a language server |
| `hypothesis` | Record an explanation and what would disprove it |
| `verify`, `recheck` | Run a check for a criterion, or run it again |
| `candidate_test`, `candidate_apply` | Try a patch in a copy of the project, then apply it |
| `review` | Check that the results cover the criteria |
| `finish` | End as `verified`, `unverified` or `blocked` |
| `learn`, `recall`, `retire` | Save, find or withdraw a procedure that worked (needs [memory](MEMORY.md)) |
| `history_search`, `history_read` | Look up earlier messages, including summarized ones |
| `analyze` | Ask separate questions about up to four excerpts |
| `status` | Show criteria and results so far |

A check stops counting as soon as any project file changes, including by the check
itself. Ignored files don't count, so keep generated files in `.gitignore`.

Running checks and testing patches need the same approval as commands. Applying a
patch needs the same approval as an edit. Neither is allowed in plan mode or
read-only mode. Copies of the project run with your user's rights unless the
[sandbox](CLI_GUIDE.md#sandbox) is on.

## Settings

Change these in `/settings`, or from the shell:

```sh
buildog config pipeline show
buildog config pipeline set review=false completion_retries=1
buildog config pipeline set enabled=false       # turn research off
buildog config pipeline reset
buildog --pipeline review=false run "Refactor the parser"    # this run only
```

These switches are all on by default: `enabled`, `guidance`, `planning`,
`observations`, `symbols`, `semantic`, `hypotheses`, `verification`, `candidates`,
`review`, `completion_gate`, `procedures`, `auto_recall`, `history` and `analysis`.
Most are named after the operation they control. `guidance` is the instructions given
to the model, `completion_gate` is the rule about finishing, and `auto_recall` offers
saved procedures without being asked.

| Limit | Default | Meaning |
| --- | ---: | --- |
| `completion_retries` | 2 | Times the model is sent back to finish properly |
| `command_timeout_secs` | 0 | Time limit for every command (0: none) |
| `semantic_timeout_secs` | 20 | Time limit for a language server |
| `diagnostic_wait_secs` | 5 | Wait for a language server's errors |
| `analysis_artifacts` | 4 | Excerpts per `analyze` |
| `analysis_timeout_secs` | 45 | Longest silence during `analyze` and `review` |
| `analysis_output_tokens` | 2048 | Answer length for `analyze` and `review` |
| `history_search_results` | 16 | Results per history search |
| `history_page_bytes` | 8000 | Bytes per `history_read` |
| `procedure_results` | 4 | Procedures returned |
| `retrieval_records` | 256 | Recent records searched |

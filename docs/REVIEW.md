# Code review: `/review`

`/review` reviews a change the way a careful reviewer would, and it does not let the model skip steps. Builder handles the mechanical parts: gathering the change, checking it out, and listing what has to be checked. The model does the judging, and its report is accepted only after every check is settled and every finding points to evidence.

```text
/review                 the uncommitted changes in this checkout
/review 37              pull request #37 on origin (also #37 or its URL)
/review feature/picker  a branch, tag or commit, against the default branch
/review lesson "TEXT"   add TEXT to this project's checklist
```

## What Builder does before the model starts

- **Intake.** For a pull request, Builder fetches `pull/N/head` and the pull request's base branch from `origin`. It reads the base branch with `gh pr view` when `gh` is installed, and otherwise uses the default branch. Either way the base is fetched, and the diff starts from the base as `origin` has it now, so commits already merged into the base are not counted as the pull request's. For a branch or commit, the base is where it diverged from the default branch. The change is checked out, detached, under `.builder/worktrees/`, and the review's tools work there: reads, searches and shell commands see the change, not your checkout. Builder never switches, stashes or writes your checkout. Fetching adds objects to the repository and updates `origin`'s copy of the base branch, as any `git fetch` does. The checkout is removed when the review ends. With no argument, the review reads your uncommitted changes in place.
- **Checklist.** Every review gets the built-in items (`B1`…), then each bullet of the project's `.builder/review.md` (`P1`…), then items derived from the diff (`D1`…). The built-in items were each written against a way a review has gone wrong:
  - a claim nobody checked;
  - a new command that was never wired in;
  - a conditional read on one branch only;
  - a timestamp shown in UTC where local time was meant;
  - tests that don't test the change;
  - docs that disagree with the code;
  - swallowed errors;
  - stray files.
- **Derived items.** The diff's added lines are read for new slash commands, `--flags`, configuration fields (in `builder-config`), environment variables, public Rust items and JavaScript functions. Each one becomes an item, such as "`find_for_help` (src/presentation/command_table.rs): called from where it is needed (search for its callers), tested". These are the checks a review of the diff alone tends to miss. Test files are skipped. At most 24 items are derived.
- **The request** holds the rules, the numbered checklist, `git diff --stat` and the diff, cut at 48 KiB. When the diff is cut, the model is told how to read the rest.

## How the review must end

During a review the model gets one extra tool, `review_report`.

- **Items.** Every checklist item needs a status:
  - `checked`, with the ids of the calls that checked it;
  - `not_applicable`, with a note saying why;
  - `not_checked`, with a note saying why.
- **Findings.** Each finding has a title, a severity (`blocker`, `major`, `minor` or `nit`), a claim, an optional `path:line`, and the ids of the calls whose output shows it.
- **Call ids.** Every request lists the calls the model can cite: their ids, tools and arguments. Local chat templates often do not show models their own call ids, so the list provides them. A search that found nothing (`rg` exiting 1) can be cited: it shows that something is absent.

When the report arrives, Builder checks two things:

1. **Shape and evidence.** Builder checks that every item has a valid status and that every cited id is a call this review actually made. Each problem is named with its place in the report (`items[1].note: required: say why`, `findings[0].evidence_call_ids: not calls this review made: …`), and the report is sent back.
2. **Second check.** For each finding, a fresh model call sees only the claim and the output of the calls it cites, and answers whether that output shows the claim. A finding its own evidence does not show is sent back, with the reason. The model then cites the right calls, narrows the claim, or drops the finding. The second check uses the same model, with none of the review's context. If the check cannot run (the call fails, or the output doesn't fit the window), the finding stands, marked "not checked".

A report is sent back at most twice. The third report is accepted as it stands:

- a finding that is still unsupported is marked **UNCONFIRMED**;
- an item without a status is marked **NOT CHECKED**;
- the remaining problems are listed under the report.

A final answer before an accepted report is sent back, just as research's completion gate sends back a final answer without a finish. The next request says the answer was sent back. After `completion_retries` rounds the run stops pending.

When a review runs out of exploration (Builder's no-progress limit), the next round does not withhold tools as it would for other work. It keeps them, tells the model to stop reading, and asks for `review_report` now: items it could not check are settled as `not_checked`.

If you pause the review with Ctrl+C, or it stops before an accepted report, Builder closes the turn and removes the checkout. Otherwise a follow-up would run as an ordinary turn in your checkout, not on the change. Run `/review` again to restart it.

While a review runs:

- **File writes are refused** in every approval mode, `--auto` and trusted included. That covers `write_file`, `edit_file`, `delete_file`, patches and write-capable subagents. A review reports what should change; it changes nothing. Shell commands still go through your normal approvals, since reviews need `git` and `rg`.
- **Subagents run inside the turn.** A subagent cannot be sent to the background, where it could outlive the checkout the review removes.
- **Background upkeep pauses.** Memory and code-index upkeep don't run in the review's checkout, and start again in yours when the review ends. Memory is set aside, so nothing learned in a disposable checkout is saved as project memory.
- **The edit-focus guard is off**, as it is for `/escalate`.
- **The model stays the same.** The review runs on the model the session is on. To review with your `routing.reviewer` model, `/escalate` first.

The accepted report is the tool's result, and the model's last message presents it to you. Findings are sorted by severity, each with its evidence ids and second-check verdict, followed by every checklist item with its status.

## Teaching it: `/review lesson`

When a review misses something, add it to the checklist:

```text
/review lesson "Check where a displayed timestamp is formatted: UTC or local"
```

The lesson is added as a bullet at the end of the `## Lessons` section of `.builder/review.md`. Builder creates the file or the section if needed. Edit the file directly to reorganize it: every bullet anywhere in it is an item, and headings and prose are ignored. Only the first 40 items are used, and each is cut to 400 bytes. The checklist comes from your checkout, never from the change under review, so a pull request cannot rewrite its own checklist.

## Evaluation

`tests/agent/review_eval.rs` replays real reviews of this repository's pull requests #37 and #40, whose answers are known. It needs a live model and network access. See [LLM_EVALUATIONS.md](LLM_EVALUATIONS.md#code-review-evaluation).

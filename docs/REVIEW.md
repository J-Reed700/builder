# Code review (`/review`)

`/review` runs a structured, evidence-checked code review over uncommitted changes, a branch, or a pull request. Builder fetches and isolates the diff, builds a numbered checklist, and rejects any report with unaddressed items or unsupported findings.

```text
/review                              uncommitted changes (uses review_panel → routing.reviewer → current model)
/review 37                           PR #37 on origin (also #37 or GitHub PR URL)
/review feature/picker               branch, tag, or commit vs. default branch
/review --panel [TARGET]             pick models interactively in run order (press `s` to save as review_panel)
/review --models m1,m2 [TARGET]      run those exact models sequentially in fresh sessions
/review --current [TARGET]           force an in-place review on the active session model
/review lesson "TEXT"                append a permanent checklist item to .builder/review.md
```

## Multi-model sequential review panel

Configure an ordered reviewer list in `config.toml`, via `/routing panel m1,m2,m3`, or interactively via `/review --panel`:

```toml
review_panel = [
  "workstation/muse-glimmer",
  "workstation/nemotron",
  "workstation/qwen3.8-27b",
]
```

When running plain `/review`:

1. **With `review_panel`:** Runs each model sequentially in exact order in a fresh isolated session (no implementer conversation bias) over the same checkout and checklist. On `llama-gate` / single-model servers, Builder swaps models automatically (waiting for running background subagents first; `Ctrl+C` ends the wait) and restores your session model on your next follow-up. With 2+ reviewers, Builder synthesizes a scoreboard, consensus findings (2+ models), unique findings, and a side-by-side checklist matrix directly into your chat.
2. **Without `review_panel`, with `routing.reviewer`:** Runs a single fresh isolated review on `routing.reviewer`.
3. **Neither set (or `--current`):** Reviews in place on the active session model.

## Intake and checklist

- **Isolated worktree:** For PRs (fetches `pull/N/head` and the PR's base branch via `gh pr view` or default branch) and branches/commits, Builder creates a detached worktree under `.builder/worktrees/` and removes it on exit—never touching, stashing, or switching your checkout. Plain `/review` inspects uncommitted changes in place.
- **Checklist sources:**
  1. **Built-in items (`B1`…):** unverified claims, unwired commands, one-branch reads, UTC vs. local time formatting, weak tests, doc/code drift, swallowed errors, stray files.
  2. **Project lessons (`P1`…):** bullets from your checkout's `.builder/review.md` (first 40 items, 400 bytes each; never read from the PR branch).
  3. **Diff-derived items (`D1`…):** up to 24 items auto-generated from newly added slash commands, CLI `--flags`, `builder-config` fields, env vars, public Rust items, and JS functions (excluding test files) to ensure callers and tests exist.
- **Diff budget:** `git diff --stat` plus up to 48 KiB of diff upfront; if truncated, the model inspects the remainder via tools.

## Verification loop (`review_report`)

During a review the model must finish by calling `review_report`:

- Every checklist item must be marked `checked` (with cited tool call IDs), `not_applicable` (with reason), or `not_checked` (with reason).
- Every finding includes title, severity (`blocker`, `major`, `minor`, `nit`), claim, optional `path:line`, and `evidence_call_ids` (even a `rg` exiting 1 can be cited as proof of absence).

Builder validates the report in two stages before accepting:

1. **Schema & citation check:** Verifies every checklist item has a valid status and every cited call ID was actually made in this review.
2. **Independent evidence check:** For each finding, a fresh tool-free call on the same model sees *only* the claim and the cited tool outputs and verifies whether the output supports the claim. Unsupported findings are sent back.

Reports are returned for revision at most twice; the third submission is accepted with any remaining unsupported findings marked **UNCONFIRMED** and missing items marked **NOT CHECKED**.

## Safeguards during a review

- **No file writes:** All file edits, patches, and write-capable subagents are refused regardless of approval mode (`--auto` included). Shell commands still follow your normal approval rules (blocked in plan mode).
- **No background subagents or upkeep:** Subagents run synchronously inside the turn; memory extraction and code-index updates pause so disposable worktree data never enters project memory.
- **Clean abort:** `Ctrl+C` closes the review turn and deletes the temporary worktree (for panels, completed reviewers' results are kept and compared).

## Project lessons (`/review lesson`)

```text
/review lesson "Check where displayed timestamps are formatted: UTC vs local"
```

Appends a bullet under `## Lessons` in `.builder/review.md` (creating the file if needed). Every Markdown bullet anywhere in `.builder/review.md` becomes a checklist item.

See [EVALUATIONS.md](EVALUATIONS.md#code-review-evaluation) for the live PR review benchmark (`tests/agent/review_eval.rs`).

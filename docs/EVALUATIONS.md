# Evaluations

Two kinds: code search tests that run offline and in CI, and tests against a real
model that you start yourself. Results are graded by code, never by another model.

## Code search

```sh
cargo run --locked --example retrieval_eval -- eval/retrieval/cases.json
```

Set `BUILDER_LOCAL_MODEL_DIR` to an installed MiniLM directory to test search by meaning
too.

Each case in the file names a project, a question and the lines that should be found:

```json
[
  {
    "id": "unique-case-id",
    "workspace": "./fixture-checkout",
    "query": "The problem, without naming the file",
    "relevant": [{ "path": "src/lib.rs", "lines": [10, 42] }],
    "source_hashes": { "src/lib.rs": "<sha256>" },
    "expectation": {
      "kind": "retrieve",
      "thresholds": { "min_file_recall": 1.0, "min_line_recall": 1.0, "max_results": 10 }
    }
  }
]
```

`expectation` is optional. Use `{"kind": "abstain"}` with an empty `relevant` list for a
question that should find nothing. A case fails if its files no longer match
`source_hashes`.

When a case fails, look for the file under `candidate_trace` in the report. If it is
there, it was found but ranked too low. If not, it was never found.

## Tests with a real model

These use the profiles in your configuration directory, and temporary projects.

```sh
export BUILDER_LIVE_CONFIG_HOME="$HOME/.config/builder"

# Continue work after a summary, follow corrections, avoid repeating mistakes
cargo test --test agent llm_evals::live_behavior_suite -- --ignored --nocapture

# Remember early, middle and recent facts over 128 turns
cargo test --test agent compaction_scale::live_many_turns_preserve_early_middle_and_recent_findings -- --ignored --nocapture

# Memory after three summaries
cargo test --test memory layered::live_repeated_memory_correction_retrieval_and_abstention -- --ignored --nocapture

# Get from reading to an actual edit
cargo test --test agent live_progress::compacted_investigation_reaches_a_real_edit -- --ignored --nocapture

# Review real pull requests from this repository (needs network access)
cargo test --test agent review_eval -- --ignored --nocapture
```

| Variable | Default | Meaning |
| --- | --- | --- |
| `BUILDER_EVAL_PROFILE` | default profile | Profile to test |
| `BUILDER_EVAL_CASE` | all | One case, or a pull request number for `review_eval` |
| `BUILDER_EVAL_MODE` | `compacted` | `compacted` (prepared summary), `history` or `generated` (the model writes the summaries) |
| `BUILDER_EVAL_MEMORY` | `off` | Turn memory on |
| `BUILDER_EVAL_REPEATS` | 1 | Runs per case, up to 10 |
| `BUILDER_EVAL_TIMEOUT_SECS` | 180 | Time limit per run (`review_eval`: 3600) |
| `BUILDER_EVAL_REQUEST_TIMEOUT_SECS` | 60 | Time limit per request (`review_eval`: 300) |
| `BUILDER_EVAL_IDLE_TIMEOUT_SECS` | 45 | Longest silence per request |
| `BUILDER_EVAL_REPORT` | | Write a JSON report to this new file |
| `BUILDER_EVAL_TRACE_DIR` | | Save the messages to this new directory |

`live_behavior_suite` reads all of these. `review_eval` reads the profile, case and first
two time limits. The 128-turn and memory tests read the profile and report. The edit
test always uses the default profile.

To compare a model with and without memory and the research tool:

```sh
BUILDER_RESEARCH_EVAL_HOME="$HOME/.config/builder" \
BUILDER_RESEARCH_EVAL_PROFILE=local \
BUILDER_RESEARCH_EVAL_REPETITIONS=3 \
BUILDER_RESEARCH_EVAL_OUTPUT=/tmp/research-eval.json \
  cargo test --test research evals::same_model_baseline_memory_and_research_ablation -- --ignored --nocapture
```

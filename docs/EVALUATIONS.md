# Evaluations

Builder ships two evaluation harnesses on top of its unit and integration tests:

- **Deterministic retrieval gates** (`examples/retrieval_eval.rs`) — offline, fast, runs in CI.
- **Live model evaluations** (`tests/agent/llm_evals.rs`, `tests/agent/compaction_scale.rs`, `tests/memory/layered.rs`, `tests/agent/review_eval.rs`, `tests/research/evals.rs`) — opt-in, contacts your configured endpoint.

All graders are deterministic (parsed JSON, file state, read-back verification, keyword checks). No LLM judge awards a pass.

---

## Retrieval evaluation (offline)

Runs against temporary databases without modifying checkouts or contacting any endpoint.

```sh
# Checked-in regression corpus (8 cases across Rust, Python, TypeScript, Go)
cargo run --locked --example retrieval_eval -- eval/retrieval/cases.json
cargo test --locked --test memory --example retrieval_eval
python3 tests/memory/retrieval_eval_cli.py target/debug/examples/retrieval_eval
```

To also evaluate local dense retrieval, point `BUILDER_LOCAL_MODEL_DIR` at an installed MiniLM directory (never downloads assets):

```sh
BUILDER_LOCAL_MODEL_DIR=/path/to/all-MiniLM-L6-v2 \
  cargo run --locked --example retrieval_eval -- eval/retrieval/cases.json
```

### Manifest format

A JSON array of cases:

```json
[
  {
    "id": "unique-case-id",
    "workspace": "./fixture-checkout",
    "query": "Issue description without target filename hints",
    "relevant": [
      { "path": "src/lib.rs", "lines": [10, 42] }
    ],
    "source_hashes": {
      "src/lib.rs": "<sha256>"
    },
    "expectation": {
      "kind": "retrieve",
      "thresholds": {
        "min_file_recall": 1.0,
        "min_line_recall": 1.0,
        "min_passage_reciprocal_rank": 0.2,
        "min_excerpt_line_recall": 1.0,
        "max_results": 10
      }
    }
  }
]
```

- `workspace` is absolute or relative to the manifest.
- `lines` are inclusive 1-based ranges; changed `source_hashes` fail loudly instead of silently reusing stale labels.
- `expectation` is optional (default: full file and selected-line recall). For negative cases, use `{"kind": "abstain"}` with `"relevant": []` — any returned result fails the gate.
- Thresholds must be in `[0, 1]`; `max_results` in `1..=20`.

Each case runs two default variants (lexical/exact with 0 vs. 2 syntax-graph hops; history off) plus a third local-dense variant when `BUILDER_LOCAL_MODEL_DIR` is set. Every case/variant must pass its gates; there is no aggregate average.

### Diagnosing a miss

Reports print to stdout (write outside the evaluated checkout so reports don't become retrieval candidates) and include `candidate_trace`: all fused candidates before per-file diversity and result caps, with separate lexical, semantic, exact, and graph ranks.

- Present in `candidate_trace` only → lost during diversity/top-K selection.
- Absent from `candidate_trace` → indexing or candidate-generation gap.

---

## Live behavioral evaluations

All live suites require `BUILDER_LIVE_CONFIG_HOME` pointing at your Builder config directory (e.g. `$HOME/.config/builder`). They run in disposable workspaces with shell execution denied (except explicit read-only commands in `review_eval` and `cargo test --offline --quiet` in research evals) and never copy real credentials or repository files into fixtures.

### Core continuation & compaction suite

Exercises five small configuration-editing scenarios (`resume_findings`, `stale_handoff`, `user_correction`, `invalid_tool_loop`, `unknown_read_only`) with strict JSON final-answer grading and read-back verification:

```sh
BUILDER_LIVE_CONFIG_HOME="$HOME/.config/builder" \
BUILDER_EVAL_REPORT="/tmp/builder-eval.json" \
  cargo test --test agent llm_evals::live_behavior_suite -- --ignored --nocapture
```

To test actual model-generated compaction across 3 compaction/reopen/continuation cycles:

```sh
BUILDER_LIVE_CONFIG_HOME="$HOME/.config/builder" \
BUILDER_EVAL_MODE=generated \
BUILDER_EVAL_REQUEST_TIMEOUT_SECS=180 \
BUILDER_EVAL_IDLE_TIMEOUT_SECS=90 \
BUILDER_EVAL_TIMEOUT_SECS=600 \
BUILDER_EVAL_REPORT="/tmp/builder-eval-generated.json" \
  cargo test --test agent llm_evals::live_behavior_suite -- --ignored --nocapture
```

#### Environment variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `BUILDER_LIVE_CONFIG_HOME` | *(required)* | Directory containing your `config.toml` |
| `BUILDER_EVAL_PROFILE` | default profile | Saved profile to test |
| `BUILDER_EVAL_CASE` | all five | Single case name (or PR number for `review_eval`) |
| `BUILDER_EVAL_MODE` | `compacted` | `compacted` (handwritten checkpoint), `history` (historical reads), or `generated` (3 live compactions) |
| `BUILDER_EVAL_MEMORY` | `off` | `off` or `on` (for paired memory comparisons) |
| `BUILDER_EVAL_REPEATS` | `1` | Independent trials (`1..=10`) |
| `BUILDER_EVAL_TIMEOUT_SECS` | `180` | Per-trial wall-clock limit (`1..=600`) |
| `BUILDER_EVAL_REQUEST_TIMEOUT_SECS` | `60` | Per-request timeout (`1..=600`) |
| `BUILDER_EVAL_IDLE_TIMEOUT_SECS` | `45` | Per-request idle timeout (`1..=600`) |
| `BUILDER_EVAL_REPORT` | *(none)* | Destination JSON path (never overwrites existing files) |
| `BUILDER_EVAL_TRACE_DIR` | *(none)* | New directory to dump post-checkpoint active messages and full history |

Reports record pass/fail reasons, elapsed time, total model requests (including compaction/extraction), serialized prompt bytes, tool counts, and repeated identical read bytes. Credentials, URLs, headers, and raw transcripts are omitted from score reports.

### Many-turn compaction & layered memory

```sh
# Offline compaction scaling (16..1024 rounds, must compact < 6000 est. tokens)
cargo test --test agent compaction_scale:: -- --nocapture

# Live 128-turn summarization and early/middle/recent recall
BUILDER_LIVE_CONFIG_HOME="$HOME/.config/builder" \
BUILDER_EVAL_REPORT="/tmp/many-turn.json" \
  cargo test --test agent compaction_scale::live_many_turns_preserve_early_middle_and_recent_findings -- --ignored --nocapture

# Offline layered source-backed memory tests
cargo test --test memory layered::

# Live 3-compaction cycle with corrections + history_search/history_read
# Optional: BUILDER_EVAL_ROUNDS=128 (range 40..=512, default 48)
BUILDER_LIVE_CONFIG_HOME="$HOME/.config/builder" \
BUILDER_EVAL_REPORT="/tmp/layered.json" \
  cargo test --test memory layered::live_repeated_memory_correction_retrieval_and_abstention -- --ignored --nocapture

# Fast live diagnostic isolating history_search/history_read schema transport
BUILDER_LIVE_CONFIG_HOME="$HOME/.config/builder" \
BUILDER_EVAL_REPORT="/tmp/history-tool.json" \
  cargo test --test memory layered::live_history_tools_accept_parameterized_operations -- --ignored --nocapture
```

### Code review evaluation

Replays [`/review`](REVIEW.md) against real PRs in this repo with known findings and known false-positive traps:

| PR | Must find | Must not claim |
| --- | --- | --- |
| `#37` | Resume picker shows `updated_at` in UTC instead of local time; help lookup hardcodes aliases instead of using `ALIASES` | `q` does not cancel menus |
| `#40` | *(none)* | A call runs twice |

```sh
BUILDER_LIVE_CONFIG_HOME="$HOME/.config/builder" \
  cargo test --test agent review_eval -- --ignored --nocapture
```

Requires network access (`git fetch` from `origin` into `.builder/worktrees/`). Optional overrides: `BUILDER_EVAL_CASE=37`, `BUILDER_EVAL_REVIEW_ROUNDS` (default `80`), `BUILDER_EVAL_TIMEOUT_SECS` (default `3600`), `BUILDER_EVAL_REQUEST_TIMEOUT_SECS` (default `300`).

### Research runtime ablation

Compares baseline, memory, and memory-plus-research on the same profile against hidden graders (permits only fixture edits and `cargo test --offline --quiet`):

```sh
BUILDER_RESEARCH_EVAL_HOME="$HOME/.config/builder" \
BUILDER_RESEARCH_EVAL_PROFILE=local \
BUILDER_RESEARCH_EVAL_REPETITIONS=3 \
BUILDER_RESEARCH_EVAL_OUTPUT=/tmp/builder-research-eval.json \
  cargo test --test research evals::same_model_baseline_memory_and_research_ablation -- --ignored --nocapture
```

### Live progress diagnostic

```sh
BUILDER_LIVE_CONFIG_HOME="$HOME/.config/builder" \
  cargo test --test agent live_progress::compacted_investigation_reaches_a_real_edit -- --ignored --nocapture
```

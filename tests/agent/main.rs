//! The agent runtime: rounds, compaction, context, failover, routing, subagents and scheduled runs.
#[path = "../support/mod.rs"]
mod support;

mod compaction_scale;
mod compaction_working_set;
mod completion;
mod context_fit;
mod failover;
mod images;
mod live_progress;
mod llm_evals;
mod model_switch;
mod no_call_count_guards;
mod parallel_tools;
mod prompt_cache;
mod resilience;
mod review_eval;
mod review_runtime;
mod routing_and_modes;
mod scheduler;
mod server_capacity;
mod startup;
mod subagent_runtime;
mod todo_runtime;
mod tool_choice;
mod undo_and_micro_compact;
mod usage_ledger;
mod worktree_subagents;

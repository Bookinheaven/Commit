//! CLI argument definitions and Git-workflow command handlers for the `commit` binary.
//!
//! Application workflow logic stays in `commit::app`, `commit::generation`,
//! `commit::hierarchical`, and `commit::git_workflow`.

pub(crate) mod args;
pub(crate) mod git_cmd;

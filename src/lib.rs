//! nanoevolve: evolutionary search over code where every mutation is a full coding-agent session.
//!
//! The engine holds no targets. A target is a directory with a nanoevolve.json manifest, a task file
//! and an evaluator, kept next to the code it optimizes; agents are commands (nanocode by default).

pub mod agent;
pub mod bandit;
pub mod config;
pub mod db;
pub mod dst;
pub mod engine;
pub mod evaluate;
pub mod guard;
pub mod init;
pub mod json;
pub mod pool;
pub mod prefs;
pub mod rotation;
pub mod run;
pub mod select;
pub mod swarm;
pub mod util;
pub mod worktree;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

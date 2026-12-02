//! Copytree: fast git worktrees for parallel coding agents.
//!
//! Each workspace is a normal linked git worktree. Copytree adds what
//! worktrees lack: dependencies installed from the package manager's shared
//! store, build caches cloned with copy-on-write, `.env` carried over, and a
//! saved ref before anything is deleted.
//!
//! The library is the same code the CLI runs, so agent orchestrators can embed
//! it: see [`workspace::new`], [`workspace::list`] and [`workspace::rm`].

pub mod cargo;
pub mod cli;
pub mod clone;
pub mod config;
pub mod deps;
pub mod git;
pub mod hook;
pub mod seed;
pub mod state;
pub mod workspace;

/// An empty scratch directory for one test.
#[cfg(test)]
pub(crate) fn test_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ct-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

//! Chain state: block replay, pool discovery + snapshot cache, zero-RPC incremental updates and
//! the local bundle verifier.

pub mod discovery;
pub mod replay;
pub mod updater;
pub mod verify;

#[cfg(test)]
mod tests;

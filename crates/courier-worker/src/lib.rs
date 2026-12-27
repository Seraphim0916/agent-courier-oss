//! Open and close a project's own workers, and copy letters between mailboxes.
#![forbid(unsafe_code)]

pub mod agy;
pub mod codex;
pub mod courier;
pub mod grok;
pub mod mail;
pub mod model;
pub mod ops;

#[cfg(test)]
mod testing;

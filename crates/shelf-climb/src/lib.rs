//! Everything `make climb` needs: a made-up history in the shape of a real one, samplers that time one
//! area each through the real store, and a plain scan to check every answer against.
//!
//! `scripts/climb.py` runs the samplers, compares builds and keeps the log.

pub mod build;
pub mod check;
pub mod dice;
pub mod history;
pub mod queries;
pub mod sample;
pub mod words;

/// Why a run could not finish. The message is for a person at a terminal.
#[derive(Debug)]
pub struct Failure(String);

impl Failure {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl<E: std::error::Error> From<E> for Failure {
    fn from(err: E) -> Self {
        Self(err.to_string())
    }
}

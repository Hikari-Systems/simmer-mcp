//! What can go wrong talking to Simmer. Framework-free.

use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No answer at all: refused, reset or timed out. During a reload this is
    /// expected — every Simmer port is closed until the new generation starts.
    #[error("Simmer is unreachable: {0}")]
    Unreachable(String),
    /// Simmer answered, and not with a 2xx. `body` is its JSON error document
    /// (violations, literal-secret paths, the current hash on a 412, …).
    #[error("Simmer answered {status}")]
    Status { status: u16, body: Value },
    #[error("Simmer's answer could not be read: {0}")]
    Decode(String),
    #[error("Simmer did not report the new configuration running within {0} s of the restart")]
    RestartTimeout(u64),
    #[error("{0}")]
    Invalid(String),
}

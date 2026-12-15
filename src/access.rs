//! Who may do what (pure; no framework).
//!
//! Two email lists set the most a person can ever do; the token's scopes set the
//! most this token can do; a caller gets the lesser of the two. Everyone else is
//! refused. See DECISIONS.md M-001.

use std::collections::BTreeSet;

pub const SCOPE_READ: &str = "mcp:read";
pub const SCOPE_WRITE: &str = "mcp:write";

/// Ordered: `Read < Write`, so `min` is the intersection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Grant {
    Read,
    Write,
}

impl Grant {
    pub fn as_str(self) -> &'static str {
        match self {
            Grant::Read => "read",
            Grant::Write => "write",
        }
    }
}

/// Why a verified token is refused outright (403 on every request).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The token resolved to no email address.
    NoEmail,
    /// The address is on neither list.
    NotListed,
    /// The token carries neither `mcp:read` nor `mcp:write`.
    NoScope,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Refusal::NoEmail => "no_email",
            Refusal::NotListed => "not_listed",
            Refusal::NoScope => "no_scope",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Refusal::NoEmail => {
                "the token names no email address, so it cannot be checked against the access lists"
            }
            Refusal::NotListed => "this account is not allowed to use this Simmer",
            Refusal::NoScope => "the token carries neither mcp:read nor mcp:write",
        }
    }
}

/// Why a write tool is refused to a caller who may read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteRefusal {
    /// The person may write, the token may not: re-authorising for
    /// `mcp:write` would help, so the 403 says so (`insufficient_scope`).
    StepUp,
    /// The person is read-only. No token can change that.
    ReadOnlyUser,
}

/// A caller who passed the lists: attached to the request for the tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub email: String,
    /// What the lists allow this person.
    pub listed: Grant,
    /// What this token's scopes allow.
    pub token: Grant,
}

impl Caller {
    pub fn grant(&self) -> Grant {
        self.listed.min(self.token)
    }

    pub fn may_write(&self) -> bool {
        self.grant() == Grant::Write
    }

    pub fn write_refusal(&self) -> Option<WriteRefusal> {
        match (self.listed, self.token) {
            (Grant::Write, Grant::Write) => None,
            (Grant::Write, Grant::Read) => Some(WriteRefusal::StepUp),
            (Grant::Read, _) => Some(WriteRefusal::ReadOnlyUser),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AccessLists {
    read_write: BTreeSet<String>,
    read_only: BTreeSet<String>,
}

/// Emails compare case-insensitively, ignoring surrounding space.
pub fn normalise(email: &str) -> String {
    email.trim().to_ascii_lowercase()
}

impl AccessLists {
    pub fn new(read_write: &[String], read_only: &[String]) -> Self {
        let set = |v: &[String]| {
            v.iter()
                .map(|e| normalise(e))
                .filter(|e| !e.is_empty())
                .collect::<BTreeSet<_>>()
        };
        Self {
            read_write: set(read_write),
            read_only: set(read_only),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.read_write.is_empty() && self.read_only.is_empty()
    }

    /// Addresses on both lists. They get read-write; startup warns.
    pub fn on_both(&self) -> Vec<String> {
        self.read_write
            .intersection(&self.read_only)
            .cloned()
            .collect()
    }

    pub fn listed(&self, email: &str) -> Option<Grant> {
        let e = normalise(email);
        if self.read_write.contains(&e) {
            Some(Grant::Write)
        } else if self.read_only.contains(&e) {
            Some(Grant::Read)
        } else {
            None
        }
    }

    pub fn decide(&self, email: Option<&str>, scopes: &[String]) -> Result<Caller, Refusal> {
        let email = email
            .map(normalise)
            .filter(|e| !e.is_empty())
            .ok_or(Refusal::NoEmail)?;
        let listed = self.listed(&email).ok_or(Refusal::NotListed)?;
        let token = token_grant(scopes).ok_or(Refusal::NoScope)?;
        Ok(Caller {
            email,
            listed,
            token,
        })
    }
}

/// What the scopes alone allow: `mcp:write` implies read.
pub fn token_grant(scopes: &[String]) -> Option<Grant> {
    if scopes.iter().any(|s| s == SCOPE_WRITE) {
        Some(Grant::Write)
    } else if scopes.iter().any(|s| s == SCOPE_READ) {
        Some(Grant::Read)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists() -> AccessLists {
        AccessLists::new(
            &["Rick@Example.com ".into(), "both@example.com".into()],
            &["oncall@example.com".into(), "both@example.com".into()],
        )
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn read_write_with_write_scope_may_write() {
        let c = lists()
            .decide(Some("rick@example.com"), &s(&["openid", "mcp:write"]))
            .unwrap();
        assert_eq!(c.grant(), Grant::Write);
        assert_eq!(c.write_refusal(), None);
    }

    #[test]
    fn emails_compare_case_insensitively_and_trimmed() {
        assert!(
            lists()
                .decide(Some("  RICK@example.COM"), &s(&["mcp:read"]))
                .is_ok()
        );
    }

    #[test]
    fn read_write_with_only_read_scope_is_told_to_step_up() {
        let c = lists()
            .decide(Some("rick@example.com"), &s(&["mcp:read"]))
            .unwrap();
        assert_eq!(c.grant(), Grant::Read);
        assert_eq!(c.write_refusal(), Some(WriteRefusal::StepUp));
    }

    #[test]
    fn read_only_never_writes_whatever_the_token_says() {
        let c = lists()
            .decide(Some("oncall@example.com"), &s(&["mcp:write"]))
            .unwrap();
        assert_eq!(c.grant(), Grant::Read);
        assert_eq!(c.write_refusal(), Some(WriteRefusal::ReadOnlyUser));
    }

    #[test]
    fn on_both_lists_is_read_write() {
        let l = lists();
        assert_eq!(l.listed("both@example.com"), Some(Grant::Write));
        assert_eq!(l.on_both(), vec!["both@example.com".to_string()]);
    }

    #[test]
    fn refusals() {
        let l = lists();
        assert_eq!(l.decide(None, &s(&["mcp:write"])), Err(Refusal::NoEmail));
        assert_eq!(
            l.decide(Some(" "), &s(&["mcp:write"])),
            Err(Refusal::NoEmail)
        );
        assert_eq!(
            l.decide(Some("eve@example.com"), &s(&["mcp:write"])),
            Err(Refusal::NotListed)
        );
        assert_eq!(
            l.decide(Some("rick@example.com"), &s(&["openid", "email"])),
            Err(Refusal::NoScope)
        );
    }

    #[test]
    fn empty_lists_refuse_everyone() {
        let l = AccessLists::new(&[], &["".into()]);
        assert!(l.is_empty());
        assert_eq!(
            l.decide(Some("rick@example.com"), &s(&["mcp:write"])),
            Err(Refusal::NotListed)
        );
    }
}

//! Crate-local Wave 0 helpers for observability redaction tests.
//! Loads DATABASE_URL for health-body scans that need a live store context.
//! Never invents a default URL or password.

#![allow(dead_code)]

#[derive(Debug, Clone)]
pub struct NotRun {
    reason: &'static str,
}

impl std::fmt::Display for NotRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not run: {}", self.reason)
    }
}

impl std::error::Error for NotRun {}

pub fn database_url() -> Result<String, NotRun> {
    match std::env::var("DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Ok(url),
        Ok(_) => Err(NotRun {
            reason: "DATABASE_URL is empty — not run",
        }),
        Err(_) => Err(NotRun {
            reason: "DATABASE_URL is unset — not run",
        }),
    }
}

pub fn require_database_url() -> String {
    match database_url() {
        Ok(url) => url,
        Err(err) => {
            eprintln!("{err}");
            panic!("{err}");
        }
    }
}

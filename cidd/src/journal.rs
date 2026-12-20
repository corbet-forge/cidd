//! The delivery journal and RFC 3339 UTC timestamps.

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// Current UTC time as RFC 3339.
pub fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("UTC time formats as RFC 3339")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub step: String,
    pub at: String,
    pub ok: bool,
    pub detail: String,
}

impl Step {
    pub fn ok(step: &str, detail: impl Into<String>) -> Self {
        Self {
            step: step.to_owned(),
            at: now(),
            ok: true,
            detail: detail.into(),
        }
    }

    pub fn failed(step: &str, detail: impl Into<String>) -> Self {
        Self {
            step: step.to_owned(),
            at: now(),
            ok: false,
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub schema: u32,
    pub repository: String,
    pub commit: String,
    pub target: String,
    pub worker: String,
    pub run: String,
    pub driver: String,
    pub started: String,
    pub finished: String,
    pub outcome: String,
    pub old_version: Option<String>,
    pub new_version: Option<String>,
    pub steps: Vec<Step>,
}

impl Journal {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repository: impl Into<String>,
        commit: impl Into<String>,
        target: impl Into<String>,
        worker: impl Into<String>,
        run: impl Into<String>,
        driver: impl Into<String>,
        started: impl Into<String>,
    ) -> Self {
        let started = started.into();
        Self {
            schema: 1,
            repository: repository.into(),
            commit: commit.into(),
            target: target.into(),
            worker: worker.into(),
            run: run.into(),
            driver: driver.into(),
            started,
            finished: String::new(),
            outcome: String::new(),
            old_version: None,
            new_version: None,
            steps: Vec::new(),
        }
    }

    pub fn finish(
        &mut self,
        outcome: &str,
        old_version: Option<String>,
        new_version: Option<String>,
    ) {
        self.outcome = outcome.to_owned();
        self.old_version = old_version;
        self.new_version = new_version;
        self.finished = now();
    }
}

/// The journal file name written to the generic package registry.
pub fn file_name(target: &str, run: &str) -> String {
    format!("delivery-{target}-{run}.json")
}

/// The commit status context of a target.
pub fn status_context(target: &str) -> String {
    format!("delivery/{target}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_rfc3339_utc() {
        let t = now();
        assert!(t.ends_with('Z'), "{t}");
        let parsed = OffsetDateTime::parse(&t, &Rfc3339).unwrap();
        assert_eq!(parsed.offset(), time::UtcOffset::UTC);
    }
}

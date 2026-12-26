use std::fmt::{self, Display};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Ok,
    Warning,
    Error,
    Unknown,
}

#[derive(Default)]
pub struct Report {
    entries: Vec<Finding>,
}

struct Finding {
    status: Status,
    label: &'static str,
    detail: String,
    hint: Option<&'static str>,
}

impl Report {
    pub(super) fn add(
        &mut self,
        status: Status,
        label: &'static str,
        detail: impl Into<String>,
        hint: Option<&'static str>,
    ) {
        self.entries.push(Finding {
            status,
            label,
            detail: detail.into(),
            hint,
        });
    }
}

impl Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for entry in &self.entries {
            let status = match entry.status {
                Status::Ok => "OK",
                Status::Warning => "WARN",
                Status::Error => "FAIL",
                Status::Unknown => "?",
            };
            writeln!(f, "[{status:<4}] {:<15} {}", entry.label, entry.detail)?;
            if let Some(hint) = entry.hint {
                writeln!(f, "       {hint}")?;
            }
        }
        Ok(())
    }
}

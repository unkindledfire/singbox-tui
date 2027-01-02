//! Diagnostic data crosses the controller boundary only after credential filtering.
use crate::{
    management::{self, Template},
    privacy,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    NotReported,
    Restored,
    Failed,
}

#[derive(Debug)]
pub struct Diagnostic {
    pub operation: &'static str,
    pub stage: &'static str,
    pub details: String,
    pub recovery: Recovery,
    pub template: Option<Template>,
    pub profile: Option<String>,
}

impl Diagnostic {
    pub fn new(operation: &'static str, stage: &'static str, message: &str) -> Self {
        let details = management::redact_log(&privacy::display(message, false), "");
        let mut details = details.lines().take(256).collect::<Vec<_>>().join("\n");
        details.truncate(details.floor_char_boundary(details.len().min(32 * 1024)));
        let recovery = if details.contains("Could not restore previous")
            || details.contains("rollback failed")
            || details.contains("Restoring configuration transaction files")
        {
            Recovery::Failed
        } else if details.contains("Previous sing-box restored")
            || details.contains("Previous configuration restored")
        {
            Recovery::Restored
        } else {
            Recovery::NotReported
        };
        // Only map known fields to fixed template identifiers. Never open a path
        // supplied by a kernel process or a remote subscription.
        let template = [
            ("route.", Template::Routing),
            ("dns.", Template::Dns),
            ("inbounds[", Template::Inbounds),
        ]
        .into_iter()
        .find_map(|(field, template)| {
            (details.contains(template.filename())
                || details
                    .split_whitespace()
                    .any(|word| word.starts_with(field)))
            .then_some(template)
        });
        let stage = if details.contains("sing-box check failed") {
            "sing-box check"
        } else {
            stage
        };
        Self {
            operation,
            stage,
            details,
            recovery,
            template,
            profile: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_fatal_field_and_recovery_without_credentials() {
        let failure = Diagnostic::new(
            "Apply",
            "Reload",
            "Previous sing-box restored: sing-box check failed\nFATAL route.rules[2]: invalid password=secret",
        );
        assert!(matches!(failure.template, Some(Template::Routing)));
        assert_eq!(failure.recovery, Recovery::Restored);
        assert_eq!(failure.stage, "sing-box check");
        assert!(!failure.details.contains("secret"));
        assert!(failure.details.contains("route.rules[2]"));
        assert_eq!(
            Diagnostic::new("Apply", "Start", "Configuration rollback failed").recovery,
            Recovery::Failed
        );
    }
}

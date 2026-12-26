use std::{borrow::Cow, net::IpAddr, sync::LazyLock};

use regex::{Captures, Regex};

pub(crate) const HIDDEN: &str = "[hidden]";

static LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b[a-z][a-z0-9+.-]{1,24}://[^\s<>"'`]+"#).expect("URL pattern")
});
static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\b").expect("UUID pattern")
});
static IP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b|\[[0-9a-f:.]+(?:%[\w.-]+)?\]|(?:[0-9a-f]*:){2,}[0-9a-f:.]*(?:%[\w.-]+)?")
        .expect("IP pattern")
});
static DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:[\pL\pN](?:[\pL\pN-]{0,61}[\pL\pN])?\.)+(?:xn--[a-z\d-]{1,59}|\pL[\pL\pN-]{0,61}\pL)\b")
        .expect("host name pattern")
});
macro_rules! secret_prefix {
    () => {
        r#"(?ix)(\b(?:public[_-]?key|short[_-]?ids?|(?:api[_-]?)?secret|password|private[_-]?key|uuid|(?:subscription|sub)[_-]?url|token|server(?:[_-]?name)?|sni)["']?\s*[:=]\s*)"#
    };
}

static KEY_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(secret_prefix!()).expect("sensitive field prefix"));
static KEYED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        secret_prefix!(),
        r#"("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\[[^\]]*(?:\]|\z)|[^\s,"'<>\[\]{}]+)"#
    ))
    .expect("sensitive field pattern")
});
static BEARER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(\bauthorization["']?\s*[:=]\s*["']?bearer\s+)[^\s"',;]+"#)
        .expect("authorization pattern")
});

#[derive(Clone, Copy, Default)]
pub(crate) enum Continuation {
    #[default]
    None,
    AwaitingValue,
    Array,
}

impl Continuation {
    pub(crate) fn conceal(&mut self, line: &str) -> bool {
        let starts_array = |text: &str| text.trim_start().starts_with('[') && !text.contains(']');
        match self {
            Self::Array => {
                if line.contains(']') {
                    *self = Self::None;
                }
                true
            }
            Self::AwaitingValue => {
                if !line.trim().is_empty() {
                    *self = if starts_array(line) {
                        Self::Array
                    } else {
                        Self::None
                    };
                }
                true
            }
            Self::None => {
                for field in KEY_PREFIX.find_iter(line) {
                    let suffix = &line[field.end()..];
                    if suffix.is_empty() {
                        *self = Self::AwaitingValue;
                    } else if starts_array(suffix) {
                        *self = Self::Array;
                        break;
                    }
                }
                false
            }
        }
    }
}

pub fn display(text: &str, enabled: bool) -> Cow<'_, str> {
    if enabled {
        Cow::Owned(mask(text))
    } else {
        terminal_text(text)
    }
}

fn terminal_text(text: &str) -> Cow<'_, str> {
    if text.chars().any(|ch| ch.is_control() && ch != '\n') {
        let plain = strip_ansi_escapes::strip(text);
        Cow::Owned(
            String::from_utf8_lossy(&plain)
                .chars()
                .map(|ch| {
                    if ch.is_control() && ch != '\n' {
                        ' '
                    } else {
                        ch
                    }
                })
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

pub fn mask(text: &str) -> String {
    let text = terminal_text(text);
    // Validate IP literals so version numbers and timestamps remain readable.
    let text = LINK.replace_all(&text, HIDDEN);
    let text = BEARER.replace_all(&text, |fields: &Captures<'_>| {
        format!("{}{HIDDEN}", &fields[1])
    });
    let text = KEYED.replace_all(&text, |fields: &Captures<'_>| {
        let value = &fields[2];
        match value.as_bytes().first() {
            Some(b'"') => format!("{}{HIDDEN:?}", &fields[1]),
            Some(b'\'') => format!("{}'{HIDDEN}'", &fields[1]),
            Some(b'[') => format!("{}[{HIDDEN:?}]", &fields[1]),
            _ => format!("{}{HIDDEN}", &fields[1]),
        }
    });
    let text = UUID.replace_all(&text, HIDDEN);
    let text = IP.replace_all(&text, |fields: &Captures<'_>| {
        let matched = &fields[0];
        let candidate = matched.trim_matches(['[', ']']).trim_end_matches('.');
        let (address, _) = candidate.split_once('%').unwrap_or((candidate, ""));
        if address.parse::<IpAddr>().is_ok() {
            if matched.ends_with('.') {
                format!("{HIDDEN}.")
            } else {
                HIDDEN.into()
            }
        } else {
            matched.into()
        }
    });
    DOMAIN.replace_all(&text, HIDDEN).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_fields_links_ids_and_network_addresses_together() {
        let mixed = concat!(
            r#"dial 香港.example, 192.0.2.2:443 or [2001:db8::2]:8443 "#,
            r#"https://https.example/private?q=credential 102d76e1-c201-4a9c-a9a0-1060cb432220 "#,
            r#"public_key="key-with-value" short_id: 'e33c' "secret":"a\tb" Authorization: Bearer some-bearer"#,
        );
        let hidden = mask(mixed);
        for fragment in [
            "香港.example",
            "192.0.2.2",
            "2001:db8",
            "credential",
            "102d76e1",
            "key-with-value",
            "e33c",
            r"a\tb",
            "some-bearer",
        ] {
            assert!(!hidden.contains(fragment), "leaked {fragment}: {hidden}");
        }
        assert!(hidden.contains("[hidden]:443"));
        assert!(hidden.contains(r#""secret":"[hidden]""#));
    }

    #[test]
    fn hides_multiline_reality_ids_and_bare_ipv6() {
        let text = r#"INFO gateway fd00:: and ::1
{"short_id": [
 "private-id",
 "another-id"
], "api_secret": "api-credential"}"#;
        let result = mask(text);
        for hidden in ["fd00", "::1", "private-id", "another-id", "api-credential"] {
            assert!(!result.contains(hidden), "{result}");
        }

        let mut stream = Continuation::default();
        assert!(!stream.conceal(r#""short_id":"#));
        assert!(stream.conceal(r#"["first","#));
        assert!(stream.conceal(r#""second"],"#));
        assert!(!stream.conceal("reloaded profile"));
    }

    #[test]
    fn retains_terminal_diagnostics_and_leaves_disabled_display_unchanged() {
        assert_eq!(
            mask("[INFO 12:30:00] core v1.14.10, PID 451"),
            "[INFO 12:30:00] core v1.14.10, PID 451"
        );
        assert_eq!(display("example.test", false), "example.test");
        assert_eq!(display("example.test", true), HIDDEN);
    }
}

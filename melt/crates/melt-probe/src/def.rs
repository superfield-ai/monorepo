//! What a probe is, and the rules a definition must meet before it can run.

use std::time::Duration;

pub const MAX_TIMEOUT: Duration = Duration::from_secs(300);
const METHODS: [&str; 5] = ["GET", "HEAD", "POST", "PUT", "DELETE"];

#[derive(Debug, Clone, PartialEq)]
pub enum Check {
    /// The response status is one of these.
    Status(Vec<u16>),
    /// The body contains this text.
    BodyContains(String),
    /// The body is JSON and the value at this JSON pointer equals this value.
    JsonEquals(String, serde_json::Value),
    /// The response has this header, whatever its value.
    HeaderPresent(String),
    /// The round trip took at most this long.
    MaxLatency(Duration),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProbeDef {
    pub name: String,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub timeout: Duration,
    pub checks: Vec<Check>,
}

fn token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn no_line_breaks(s: &str) -> bool {
    !s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

impl ProbeDef {
    /// Every problem, so an author fixes them in one pass. Empty means the probe may run.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let name_ok = !self.name.is_empty()
            && self.name.len() <= 64
            && self.name.starts_with(|c: char| c.is_ascii_lowercase())
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !name_ok {
            out.push(
                "name must be lowercase letters, digits, and dashes, starting with a letter".into(),
            );
        }
        if !METHODS.contains(&self.method.as_str()) {
            out.push(format!("method must be one of {}", METHODS.join(", ")));
        }
        let rest = self
            .url
            .strip_prefix("https://")
            .or_else(|| self.url.strip_prefix("http://"));
        if rest.is_none_or(|r| {
            let authority = r.split(['/', '?', '#']).next().unwrap_or("");
            let host = authority.rsplit('@').next().unwrap_or("");
            host.is_empty() || host.starts_with(':')
        }) || !no_line_breaks(&self.url)
            || self.url.contains(' ')
        {
            out.push(
                "url must be http or https with a host, and hold no spaces or line breaks".into(),
            );
        }
        for (k, v) in &self.headers {
            if !token(k) || !no_line_breaks(v) {
                out.push(format!(
                    "header {k:?} has a bad name or a value with line breaks"
                ));
            }
            if k.eq_ignore_ascii_case("traceparent") {
                out.push("the probe sets traceparent itself, so it may not be a header".into());
            }
        }
        if self.timeout.is_zero() || self.timeout > MAX_TIMEOUT {
            out.push("timeout must be more than zero and at most 5 minutes".into());
        }
        if self.checks.is_empty() {
            out.push("a probe with no checks proves nothing, so it needs at least one".into());
        } else if self
            .checks
            .iter()
            .all(|check| matches!(check, Check::MaxLatency(_)))
        {
            out.push("a probe needs a check of the response status, body, or headers".into());
        }
        for c in &self.checks {
            match c {
                Check::Status(codes)
                    if codes.is_empty() || codes.iter().any(|c| !(100..=599).contains(c)) =>
                {
                    out.push("status check needs codes between 100 and 599".into())
                }
                Check::BodyContains(t) if t.is_empty() => out.push("body check needs text".into()),
                Check::JsonEquals(p, _) if !(p.is_empty() || p.starts_with('/')) => {
                    out.push("json pointer must be empty or start with /".into())
                }
                Check::HeaderPresent(h) if !token(h) => {
                    out.push("header check needs a header name".into())
                }
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
pub(crate) fn sample() -> ProbeDef {
    ProbeDef {
        name: "orders-health".into(),
        method: "GET".into(),
        url: "https://app.example.com/health?token=secret".into(),
        headers: vec![("Authorization".into(), "Bearer s3cret".into())],
        body: None,
        timeout: Duration::from_secs(10),
        checks: vec![Check::Status(vec![200])],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_good_definition_has_no_problems() {
        assert_eq!(sample().problems(), Vec::<String>::new());
    }

    #[test]
    fn each_rule_catches_its_case() {
        type Case = (&'static str, Box<dyn Fn(&mut ProbeDef)>);
        let cases: Vec<Case> = vec![
            ("name", Box::new(|d| d.name = "Bad Name".into())),
            ("empty name", Box::new(|d| d.name.clear())),
            ("method", Box::new(|d| d.method = "TRACE".into())),
            ("scheme", Box::new(|d| d.url = "ftp://x".into())),
            ("no host", Box::new(|d| d.url = "https:///path".into())),
            (
                "query without host",
                Box::new(|d| d.url = "https://?x=1".into()),
            ),
            ("url space", Box::new(|d| d.url = "https://a b".into())),
            (
                "url newline",
                Box::new(|d| d.url = "https://a\r\nHost: evil".into()),
            ),
            (
                "header name",
                Box::new(|d| d.headers = vec![("Bad Name".into(), "v".into())]),
            ),
            (
                "header value",
                Box::new(|d| d.headers = vec![("X".into(), "a\r\nB: c".into())]),
            ),
            (
                "traceparent",
                Box::new(|d| d.headers = vec![("TraceParent".into(), "x".into())]),
            ),
            ("zero timeout", Box::new(|d| d.timeout = Duration::ZERO)),
            (
                "long timeout",
                Box::new(|d| d.timeout = Duration::from_secs(301)),
            ),
            ("no checks", Box::new(|d| d.checks.clear())),
            (
                "latency only",
                Box::new(|d| d.checks = vec![Check::MaxLatency(Duration::from_secs(1))]),
            ),
            (
                "empty status",
                Box::new(|d| d.checks = vec![Check::Status(vec![])]),
            ),
            (
                "odd status",
                Box::new(|d| d.checks = vec![Check::Status(vec![99])]),
            ),
            (
                "empty body text",
                Box::new(|d| d.checks = vec![Check::BodyContains(String::new())]),
            ),
            (
                "pointer",
                Box::new(|d| d.checks = vec![Check::JsonEquals("a/b".into(), 1.into())]),
            ),
            (
                "header check",
                Box::new(|d| d.checks = vec![Check::HeaderPresent("a b".into())]),
            ),
        ];
        for (label, mutate) in cases {
            let mut d = sample();
            mutate(&mut d);
            assert!(!d.problems().is_empty(), "{label} was accepted");
        }
    }

    #[test]
    fn boundaries_are_accepted() {
        let mut d = sample();
        d.timeout = MAX_TIMEOUT;
        d.url = "http://target.internal:8080".into();
        d.checks = vec![
            Check::Status(vec![100, 599]),
            Check::JsonEquals(String::new(), 1.into()),
        ];
        assert_eq!(d.problems(), Vec::<String>::new());
    }
}

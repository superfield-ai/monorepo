//! Wrapper for values that must never reach a log. Blueprint: IMPL-DATA-RS-037.

use std::fmt;

/// Holds a sensitive value. `Debug` and `Display` print a fixed marker.
/// Read the value only through [`Redacted::expose`], which is easy to grep for.
pub struct Redacted<T>(T);

impl<T> Redacted<T> {
    pub fn new(value: T) -> Self {
        Redacted(value)
    }

    pub fn expose(&self) -> &T {
        &self.0
    }

    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl<T> fmt::Display for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_hides_the_value() {
        let r = Redacted::new("hunter2".to_string());
        assert_eq!(format!("{r:?}"), "[redacted]");
        assert_eq!(format!("{r}"), "[redacted]");
        assert_eq!(r.expose(), "hunter2");
    }

    #[test]
    fn nested_debug_hides_the_value() {
        #[derive(Debug)]
        struct Holder {
            _secret: Redacted<String>,
        }
        let h = Holder {
            _secret: Redacted::new("hunter2".into()),
        };
        assert!(!format!("{h:?}").contains("hunter2"));
    }
}

//! Escaping for the few places SQL cannot take a bound parameter: identifiers and DDL literals such as
//! `CREATE ROLE ... PASSWORD`. Never use these for row values. Row values are always bound parameters.
//!
//! The escaping is the codec's port of libpq's `PQescapeIdentifier` and `PQescapeLiteral`. This layer adds one rule:
//! a NUL byte is refused, because Postgres would cut the statement there.

use postgres_protocol::escape::{escape_identifier, escape_literal};

#[derive(Debug, PartialEq, Eq)]
pub struct NulByte;

pub fn quote_ident(s: &str) -> Result<String, NulByte> {
    if s.contains('\0') {
        return Err(NulByte);
    }
    Ok(escape_identifier(s))
}

/// A literal with a backslash comes back as ` E'...'`, with a leading space, so it is correct whatever
/// `standard_conforming_strings` says.
pub fn quote_literal(s: &str) -> Result<String, NulByte> {
    if s.contains('\0') {
        return Err(NulByte);
    }
    Ok(escape_literal(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers() {
        assert_eq!(quote_ident("app_rw").unwrap(), "\"app_rw\"");
        assert_eq!(quote_ident("we\"ird").unwrap(), "\"we\"\"ird\"");
        assert_eq!(quote_ident("a\0b"), Err(NulByte));
    }

    #[test]
    fn literals() {
        assert_eq!(quote_literal("plain").unwrap(), "'plain'");
        assert_eq!(quote_literal("it's").unwrap(), "'it''s'");
        assert_eq!(quote_literal("a\\b'c").unwrap(), " E'a\\\\b''c'");
        assert_eq!(quote_literal("a\0"), Err(NulByte));
    }
}

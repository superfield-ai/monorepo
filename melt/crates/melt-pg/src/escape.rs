//! Escaping for the few places SQL cannot take a bound parameter: identifiers and DDL literals such as
//! `CREATE ROLE ... PASSWORD`. Never use these for row values. Row values are always bound parameters.
//! Mirrors libpq's `PQescapeIdentifier` and `PQescapeLiteral`.

#[derive(Debug, PartialEq, Eq)]
pub struct NulByte;

pub fn quote_ident(s: &str) -> Result<String, NulByte> {
    if s.contains('\0') {
        return Err(NulByte);
    }
    Ok(format!("\"{}\"", s.replace('"', "\"\"")))
}

pub fn quote_literal(s: &str) -> Result<String, NulByte> {
    if s.contains('\0') {
        return Err(NulByte);
    }
    let body = s.replace('\'', "''");
    if s.contains('\\') {
        // Backslashes are only literal in standard strings. The E prefix makes the result correct
        // whatever `standard_conforming_strings` says.
        Ok(format!("E'{}'", body.replace('\\', "\\\\")))
    } else {
        Ok(format!("'{body}'"))
    }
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
        assert_eq!(quote_literal("a\\b'c").unwrap(), "E'a\\\\b''c'");
        assert_eq!(quote_literal("a\0"), Err(NulByte));
    }
}

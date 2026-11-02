//! `application/x-www-form-urlencoded` bodies, which is what the sign-in form posts.

use std::collections::HashMap;

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hi = hex(*bytes.get(i + 1)?)?;
                let lo = hex(*bytes.get(i + 2)?)?;
                out.push(hi << 4 | lo);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// The fields of a form body. A pair that does not decode is dropped. The first of a repeated name wins.
pub fn parse(body: &[u8]) -> HashMap<String, String> {
    let mut fields = HashMap::new();
    let Ok(text) = std::str::from_utf8(body) else {
        return fields;
    };
    for pair in text.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if let (Some(k), Some(v)) = (decode(k), decode(v)) {
            fields.entry(k).or_insert(v);
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_plus_and_percent() {
        let f = parse(b"username=ada+l&password=p%40ss%26word");
        assert_eq!(f["username"], "ada l");
        assert_eq!(f["password"], "p@ss&word");
    }

    #[test]
    fn a_bad_escape_drops_the_pair() {
        let f = parse(b"a=%zz&b=ok");
        assert!(!f.contains_key("a"));
        assert_eq!(f["b"], "ok");
    }

    #[test]
    fn the_first_repeat_wins() {
        assert_eq!(parse(b"a=1&a=2")["a"], "1");
    }
}

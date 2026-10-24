use footprint_core::Item;

pub fn encode(item: &Item) -> String {
    serde_json::to_string(item).unwrap()
}

#[cfg(test)]
mod tests {
    #[test]
    fn encodes() {
        let s = super::encode(&footprint_core::make(7, "x"));
        assert_eq!(s, r#"{"id":7,"name":"x"}"#);
    }
}

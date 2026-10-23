use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: u32,
    pub name: String,
}

pub fn make(id: u32, name: &str) -> Item {
    Item {
        id,
        name: name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn makes_an_item() {
        assert_eq!(super::make(1, "a").id, 1);
    }
}

fn greeting() -> &'static str {
    "hello"
}

fn main() {
    println!("{}", greeting());
}

#[cfg(test)]
mod tests {
    #[test]
    fn it_greets() {
        assert_eq!(super::greeting(), "hello");
    }
}

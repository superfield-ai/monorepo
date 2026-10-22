use clap::Parser;
use serde::Serialize;

/// A small command-line program: the shape of most first projects.
#[derive(Parser)]
struct Args {
    /// Name to greet.
    #[arg(long, default_value = "world")]
    name: String,
    /// Repeat the greeting.
    #[arg(long, default_value_t = 1)]
    times: u32,
}

#[derive(Serialize)]
struct Greeting {
    message: String,
    times: u32,
}

fn greet(args: &Args) -> Greeting {
    Greeting {
        message: format!("hello, {}", args.name),
        times: args.times,
    }
}

fn main() {
    let args = Args::parse();
    println!("{}", serde_json::to_string(&greet(&args)).unwrap());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greeting_is_json() {
        let g = greet(&Args {
            name: "ada".into(),
            times: 2,
        });
        assert_eq!(
            serde_json::to_string(&g).unwrap(),
            r#"{"message":"hello, ada","times":2}"#
        );
    }
}

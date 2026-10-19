//! The `sharp` binary. See `docs/git-backed-design.md` §10.

fn main() {
    std::process::exit(sharp::cli::main());
}

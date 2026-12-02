//! Fill the user's melt image store with every pinned test image (`testimages::PINNED`), so that a run with no egress
//! finds them. `scripts/ci-image-hand-run.sh seed` runs this on the host. An image already in the store is not pulled
//! again.

use melt_runtime::testimages::{ensure, PINNED};

fn main() -> std::process::ExitCode {
    for reference in PINNED {
        match ensure(reference) {
            Ok(store) => println!("{} holds {reference}", store.display()),
            Err(e) => {
                eprintln!("cannot seed the pinned test image {reference}: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }
    println!("all {} pinned test images are in the store", PINNED.len());
    std::process::ExitCode::SUCCESS
}

//! Fill the user's melt image store with the pinned Postgres test images, so that a run with no egress finds them.
//! `scripts/ci-image-hand-run.sh seed` runs this on the host. An image already in the store is not pulled again.

fn main() -> std::process::ExitCode {
    match melt_runtime::testpg::ensure_images() {
        Ok(store) => {
            println!("the pinned Postgres test images are in {}", store.display());
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("cannot seed the pinned Postgres test images: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

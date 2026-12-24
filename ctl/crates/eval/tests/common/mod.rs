#![allow(dead_code)]
use forge_eval::Manifest;
use std::path::PathBuf;

pub const FIXTURE: &str = include_str!("../fixtures/manifest.json");

pub fn manifest() -> Manifest {
    Manifest::load(FIXTURE).expect("the fixture manifest is valid")
}

/// A fresh scratch directory under the target dir, never the working tree.
pub fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

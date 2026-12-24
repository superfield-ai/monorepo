//! A bare repository that only plain `git push` feeds, for the forge tests.
//!
//! An agent works in an ordinary clone with the `git` program. Nothing here writes a Sharp trailer, a Sharp note
//! or an operation log entry, so what a test sees under `refs/sharp/` is Sharp's own work. The `git` binary is the
//! agent's. Sharp's code never starts it.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use sharp::gitlib::{self, ObjectId, Repo};

pub const MAIN: &str = "refs/heads/main";

/// Run `git` in `dir` as an agent called `Agent`, and return its trimmed stdout.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = try_git(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub fn try_git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Agent")
        .env("GIT_AUTHOR_EMAIL", "agent@example.invalid")
        .env("GIT_COMMITTER_NAME", "Agent")
        .env("GIT_COMMITTER_EMAIL", "agent@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("the git binary must be on PATH")
}

/// The server's bare repository and one agent's clone of it.
pub struct Pushed {
    dir: tempfile::TempDir,
}

impl Pushed {
    /// A repository whose `main` holds `files`, pushed once.
    pub fn new(files: &[(&str, &str)]) -> Pushed {
        let p = Pushed {
            dir: tempfile::tempdir().unwrap(),
        };
        git(
            p.dir.path(),
            &["init", "-q", "--bare", "-b", "main", "r.git"],
        );
        git(p.dir.path(), &["init", "-q", "-b", "main", "work"]);
        git(&p.work(), &["remote", "add", "origin", "../r.git"]);
        p.write(files);
        p.commit("base");
        git(&p.work(), &["push", "-q", "origin", "main"]);
        p
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn bare(&self) -> PathBuf {
        self.dir.path().join("r.git")
    }

    pub fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    /// The bare repository, opened afresh as a server does for each request.
    pub fn repo(&self) -> Repo {
        gitlib::open(Some(&self.bare())).unwrap()
    }

    pub fn write(&self, files: &[(&str, &str)]) {
        for (path, content) in files {
            let p = self.work().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
    }

    pub fn commit(&self, message: &str) -> String {
        git(&self.work(), &["add", "-A"]);
        git(&self.work(), &["commit", "-q", "-m", message]);
        git(&self.work(), &["rev-parse", "HEAD"])
    }

    /// Branch `name` off `from`, commit `files` on it and push it. Returns the pushed commit.
    pub fn branch(&self, name: &str, from: &str, files: &[(&str, &str)]) -> String {
        git(&self.work(), &["checkout", "-q", "-B", name, from]);
        self.write(files);
        let oid = self.commit(&format!("{name}: change"));
        git(&self.work(), &["push", "-q", "origin", name]);
        oid
    }

    /// Commit `files` on `main` and push it, as a second agent's plain push would.
    pub fn advance_main(&self, files: &[(&str, &str)]) -> String {
        git(&self.work(), &["fetch", "-q", "origin"]);
        self.branch("main", "origin/main", files)
    }

    pub fn tip(&self, refname: &str) -> Option<String> {
        gitlib::ref_target(&self.repo(), refname)
            .unwrap()
            .map(|id| id.to_hex())
    }

    /// Every ref of the bare repository with its target, as `git` lists them.
    pub fn refs(&self) -> Vec<String> {
        git(
            &self.bare(),
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    /// The text of `path` at `rev`, read by `git` and not by Sharp.
    pub fn show(&self, rev: &str, path: &str) -> String {
        let out = try_git(&self.bare(), &["show", &format!("{rev}:{path}")]);
        assert!(out.status.success(), "{rev}:{path} is absent");
        String::from_utf8(out.stdout).unwrap()
    }

    pub fn fsck(&self) {
        git(&self.bare(), &["fsck", "--strict", "--no-dangling"]);
    }
}

pub fn oid(hex: &str) -> ObjectId {
    ObjectId::from_hex(hex).unwrap()
}

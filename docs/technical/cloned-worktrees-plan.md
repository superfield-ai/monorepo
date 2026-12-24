# Plan: new worktrees are clones

Status: proposed on 23 December 2026. Nothing here is built yet.

## Goal

A new monorepo worktree costs almost no disk and builds almost nothing. It starts as a clone of one built copy of `main`. Only blocks that later change take new space.

## What the test showed

`superfield-platform` tests, plain cargo, on the XFS volume.

| Case                                           | Result                            |
| ---------------------------------------------- | --------------------------------- |
| Clone a built copy                             | under 1 s, 12 MB                  |
| Build in the clone                             | 11 s, no crate compiled           |
| The same, with a new time on every source file | 87 s, 25 crates compiled, 6475 MB |

The clone must keep file times. A new checkout with a copied build folder loses most of the saving. 466 dependency files in the clone still named the first copy's path.

## Design

- One XFS volume holds every project's principal checkout, worktrees, build folders and caches. Cloning works only inside one volume.
- Each path stays what it is today. A bind mount puts the volume's folder at the old path, so git links, scripts and agent memory keep working.
- The principal checkout is the seed. Its build folder is rebuilt on `main` after each merge. No second copy is kept.
- A new worktree is `cp -a --reflink=always` of the principal checkout, registered with git. Git then rewrites only the files that differ.
- Each worktree keeps its own build folder, cloned from the seed. A shared one can reuse stale output, because cargo judges freshness by file time.
- Each project has one cache folder on the volume, for work the seed does not hold.
- A script refuses to make a worktree when the volume is not mounted.

## Size

Measured on 23 December 2026, on `/drive2` with 633 GB free. The volume is 200 GB.

| Data                             | Now                          | Moves                                    |
| -------------------------------- | ---------------------------- | ---------------------------------------- |
| Worktrees                        | 317 GB                       | Sources only. Build folders are rebuilt. |
| carbonext principal checkout     | 91 GB                        | Sources only                             |
| monorepo container build folders | 84 GB                        | Rebuilt                                  |
| Compile caches                   | 36 GB                        | Rebuilt                                  |
| monorepo principal checkout      | 29 GB, 28 GB of it `target/` | Sources only                             |

A volume limit of 500 GB leaves room for builds. The file uses disk only as data is written.

## Moving a project

A project moves only when no process uses it. Copying from ext4 is a full copy, so build folders are left behind. The old folder is renamed, not deleted, until the project builds and `git worktree list` is right.

## Checklist

### Prove it first

- [ ] A clone registers as a git worktree, and `git status` in it is clean.
- [ ] A branch that changes one file rebuilds only what that file reaches.
- [ ] A change in the clone is compiled from the clone's files, never the seed's. Defeat run: break a source file in the clone, and the build fails.
- [ ] Tests pass in the clone after the seed is deleted.

### Build it

- [ ] A script moves one project to the volume and refuses while any process uses it.
- [ ] The bind mounts and the volume mount after a reboot.
- [ ] A script makes a cloned worktree, and a self-test covers the unmounted volume.
- [ ] The worktree creation hook and `op-worktree.sh` in `~/.agents` use the script. These are outside this repo.

### Move, one project at a time

- [ ] monorepo, the Rust project that the tests cover.
- [ ] robotmoney. `robotmoney-frontend` has no Rust, so only its checkouts and worktrees move. `robotmoney-core` holds Cargo files.
- [ ] carbonext, after the owner says its demo may stop.

### Container test runs

- [ ] Test whether a container build folder cloned from a seed is reused.
- [ ] If it is, `ci-image-hand-run.sh` and `integration-batch.sh` keep build folders on the volume and clone them.

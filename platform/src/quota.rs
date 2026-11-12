//! Git quotas: a size cap on each repository and on each tenant, and a push rate cap on each tenant.
//!
//! The policy and its defaults are in `platform/docs/architecture.md`, "Git quotas". The edge enforces the
//! push rate before it calls the worker. The worker enforces the size caps. It tells `git-receive-pack` how
//! much room is left through `receive.maxInputSize`, so Git refuses an oversized pack as it streams in. Git
//! receives a pack into a quarantine directory and deletes it when the push fails, so a refused push leaves
//! the repository as it was.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use melt_auth::ratelimit::{BucketConfig, RateLimiter};

/// The default size cap of one repository: 1 GiB.
pub const DEFAULT_REPO_MAX_BYTES: u64 = 1 << 30;
/// The default size cap of all of one tenant's repositories together: 4 GiB.
pub const DEFAULT_TENANT_MAX_BYTES: u64 = 4 << 30;
/// The default burst: pushes a tenant may make at once.
pub const DEFAULT_PUSH_BURST: u32 = 20;
/// The default sustained push rate, per minute.
pub const DEFAULT_PUSHES_PER_MINUTE: u32 = 10;
/// The default size cap of one artifact: 10 MiB.
pub const DEFAULT_ARTIFACT_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// The default size cap of artifacts per request: 25 MiB.
pub const DEFAULT_REQUEST_MAX_ARTIFACT_BYTES: u64 = 25 * 1024 * 1024;
/// The default size cap of all of one tenant's artifacts together: 50 MiB.
pub const DEFAULT_TENANT_MAX_ARTIFACT_BYTES: u64 = 50 * 1024 * 1024;
/// The default maximum concurrent active service requests per tenant.
pub const DEFAULT_TENANT_MAX_CONCURRENT_REQUESTS: u64 = 10;

/// The settings the worker reads. The API passes them on to the worker process.
pub const WORKER_ENV: [&str; 8] = [
    "PLATFORM_SNAPSHOT_MAX_ENTRIES",
    "PLATFORM_SNAPSHOT_MAX_TREE_BYTES",
    "PLATFORM_GIT_REPO_MAX_BYTES",
    "PLATFORM_GIT_TENANT_MAX_BYTES",
    "PLATFORM_ARTIFACT_MAX_BYTES",
    "PLATFORM_ARTIFACT_REQUEST_MAX_BYTES",
    "PLATFORM_ARTIFACT_TENANT_MAX_BYTES",
    "PLATFORM_TENANT_MAX_CONCURRENT_REQUESTS",
];

/// Most keys (tenants, or principals without one) the push limiter tracks. More share one overflow bucket.
const MAX_TRACKED_PRINCIPALS: usize = 100_000;

fn env_number(name: &str, default: u64, min: u64, max: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Err(_) => Ok(default),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (min..=max).contains(&n) => Ok(n),
            _ => Err(format!("{name} must be a whole number from {min} to {max}")),
        },
    }
}

/// The artifact limits: (single artifact, request total, tenant total).
pub fn artifact_limits() -> (u64, u64, u64) {
    let max_art = env_number(
        "PLATFORM_ARTIFACT_MAX_BYTES",
        DEFAULT_ARTIFACT_MAX_BYTES,
        1,
        1 << 30,
    )
    .unwrap_or(DEFAULT_ARTIFACT_MAX_BYTES);
    let max_req = env_number(
        "PLATFORM_ARTIFACT_REQUEST_MAX_BYTES",
        DEFAULT_REQUEST_MAX_ARTIFACT_BYTES,
        1,
        1 << 30,
    )
    .unwrap_or(DEFAULT_REQUEST_MAX_ARTIFACT_BYTES);
    let max_tenant = env_number(
        "PLATFORM_ARTIFACT_TENANT_MAX_BYTES",
        DEFAULT_TENANT_MAX_ARTIFACT_BYTES,
        1,
        1 << 30,
    )
    .unwrap_or(DEFAULT_TENANT_MAX_ARTIFACT_BYTES);
    (max_art, max_req, max_tenant)
}

/// The default most files in one source snapshot.
pub const DEFAULT_SNAPSHOT_MAX_ENTRIES: u64 = 20_000;
/// The default most bytes of `git ls-tree` output admission reads: 8 MiB.
pub const DEFAULT_SNAPSHOT_MAX_TREE_BYTES: u64 = 8 * 1024 * 1024;

/// The source snapshot tree limits: (most files, most bytes of tree listing).
pub fn snapshot_tree_limits() -> (u64, u64) {
    let entries = env_number(
        "PLATFORM_SNAPSHOT_MAX_ENTRIES",
        DEFAULT_SNAPSHOT_MAX_ENTRIES,
        1,
        10_000_000,
    )
    .unwrap_or(DEFAULT_SNAPSHOT_MAX_ENTRIES);
    let listing = env_number(
        "PLATFORM_SNAPSHOT_MAX_TREE_BYTES",
        DEFAULT_SNAPSHOT_MAX_TREE_BYTES,
        1,
        1 << 30,
    )
    .unwrap_or(DEFAULT_SNAPSHOT_MAX_TREE_BYTES);
    (entries, listing)
}

/// The concurrent request limit for one tenant.
pub fn tenant_concurrent_request_limit() -> u64 {
    env_number(
        "PLATFORM_TENANT_MAX_CONCURRENT_REQUESTS",
        DEFAULT_TENANT_MAX_CONCURRENT_REQUESTS,
        1,
        100_000,
    )
    .unwrap_or(DEFAULT_TENANT_MAX_CONCURRENT_REQUESTS)
}

/// The default open-route rate: requests one source may make, at once and per minute, to the open routes that
/// write a row (`edge::RATE_LIMITED_OPEN_ROUTES`).
pub const DEFAULT_OPEN_ROUTE_RATE: u32 = 60;

/// Most sources the open-route limiter tracks. More share one overflow bucket.
const MAX_TRACKED_SOURCES: usize = 100_000;

/// The per-source rate cap on the open onboarding routes that write a row (`platform/docs/onboarding.md`,
/// section 2, and `platform/docs/architecture.md`, "Open-route rate limit"). One number is both the burst and the
/// sustained rate per minute. The edge enforces it with melt-http's `rate_limit_paths`, keyed by the peer address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenRouteRate {
    pub per_minute: u32,
}

impl OpenRouteRate {
    /// From `PLATFORM_OPEN_ROUTE_RATE`.
    pub fn from_env() -> Result<OpenRouteRate, String> {
        Ok(OpenRouteRate {
            per_minute: env_number(
                "PLATFORM_OPEN_ROUTE_RATE",
                DEFAULT_OPEN_ROUTE_RATE.into(),
                1,
                1_000_000,
            )? as u32,
        })
    }

    /// The limiter the edge's open-route layer takes.
    pub fn limiter(self) -> RateLimiter {
        RateLimiter::new(BucketConfig {
            capacity: self.per_minute,
            refill_per_sec: f64::from(self.per_minute) / 60.0,
            max_keys: MAX_TRACKED_SOURCES,
        })
    }
}

/// The push rate cap. A push is one `POST .../git-receive-pack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushRate {
    pub burst: u32,
    pub per_minute: u32,
}

impl PushRate {
    /// From `PLATFORM_GIT_PUSH_BURST` and `PLATFORM_GIT_PUSHES_PER_MINUTE`.
    pub fn from_env() -> Result<PushRate, String> {
        let max = 1_000_000;
        Ok(PushRate {
            burst: env_number("PLATFORM_GIT_PUSH_BURST", DEFAULT_PUSH_BURST.into(), 1, max)? as u32,
            per_minute: env_number(
                "PLATFORM_GIT_PUSHES_PER_MINUTE",
                DEFAULT_PUSHES_PER_MINUTE.into(),
                1,
                max,
            )? as u32,
        })
    }
}

/// The edge's push limiter, keyed by the pushing agent's tenant, or by the verified principal when it has none
/// (`edge::push_rate_key`).
pub struct PushLimiter {
    rate: PushRate,
    limiter: RateLimiter,
}

impl PushLimiter {
    pub fn new(rate: PushRate) -> PushLimiter {
        PushLimiter {
            rate,
            limiter: RateLimiter::new(BucketConfig {
                capacity: rate.burst,
                refill_per_sec: f64::from(rate.per_minute) / 60.0,
                max_keys: MAX_TRACKED_PRINCIPALS,
            }),
        }
    }

    /// `None` when the push may go ahead. Otherwise the whole seconds to wait, at least one, and the message.
    pub fn check(&self, key: &str) -> Option<(u64, String)> {
        use melt_auth::ratelimit::Decision;
        match self.limiter.check(key, std::time::Instant::now()) {
            Decision::Allowed => None,
            Decision::Denied { retry_after } => {
                let secs = whole_seconds(retry_after);
                Some((
                    secs,
                    format!(
                        "push refused: the push rate cap is {} pushes at once and {} per minute. Retry after {secs} seconds.\n",
                        self.rate.burst, self.rate.per_minute
                    ),
                ))
            }
        }
    }
}

fn whole_seconds(d: Duration) -> u64 {
    (d.as_secs() + u64::from(d.subsec_nanos() > 0)).max(1)
}

/// The size caps, and one lock per owner so two pushes to one tenant never share the same room.
pub struct SizeCaps {
    pub repo_max_bytes: u64,
    pub tenant_max_bytes: u64,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// How much a push may still add, or why it may add nothing.
#[derive(Debug, PartialEq, Eq)]
pub enum Room {
    Bytes(u64),
    Full(String),
}

impl SizeCaps {
    pub fn new(repo_max_bytes: u64, tenant_max_bytes: u64) -> SizeCaps {
        SizeCaps {
            repo_max_bytes,
            tenant_max_bytes,
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// From `PLATFORM_GIT_REPO_MAX_BYTES` and `PLATFORM_GIT_TENANT_MAX_BYTES`.
    pub fn from_env() -> Result<SizeCaps, String> {
        let max = 1 << 50;
        Ok(SizeCaps::new(
            env_number(
                "PLATFORM_GIT_REPO_MAX_BYTES",
                DEFAULT_REPO_MAX_BYTES,
                1,
                max,
            )?,
            env_number(
                "PLATFORM_GIT_TENANT_MAX_BYTES",
                DEFAULT_TENANT_MAX_BYTES,
                1,
                max,
            )?,
        ))
    }

    /// Hold the owner's push lock. The worker holds it while a push runs, so the room it measured stays true.
    pub async fn lock(&self, owner: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut map = self.locks.lock().unwrap_or_else(|p| p.into_inner());
            // Drop the locks nobody holds, so the map stays as small as the pushes in flight.
            map.retain(|_, l| Arc::strong_count(l) > 1);
            map.entry(owner.to_string()).or_default().clone()
        };
        lock.lock_owned().await
    }

    /// The room left in `repos/<owner>/<name>.git` under both caps. Only object storage counts, since that
    /// is what a push adds to.
    pub fn room(&self, repos: &Path, owner: &str, name: &str) -> Room {
        let owner_dir = repos.join(owner);
        let repo = objects_bytes(&owner_dir.join(format!("{name}.git")));
        let tenant = std::fs::read_dir(&owner_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| objects_bytes(&e.path()))
                    .sum::<u64>()
            })
            .unwrap_or(repo);
        let room = self
            .repo_max_bytes
            .saturating_sub(repo)
            .min(self.tenant_max_bytes.saturating_sub(tenant));
        if room > 0 {
            return Room::Bytes(room);
        }
        Room::Full(format!(
            "push refused: the size cap is reached. This repository holds {repo} of {} bytes. This tenant holds {tenant} of {} bytes.\n",
            self.repo_max_bytes, self.tenant_max_bytes
        ))
    }
}

fn objects_bytes(repo: &Path) -> u64 {
    tree_bytes(&repo.join("objects"))
}

/// The bytes in every file under `dir`. Symbolic links are not followed.
fn tree_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(meta) = e.path().symlink_metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(e.path());
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_is_the_smaller_of_the_two_caps() {
        let root = std::env::temp_dir().join(format!("platform-quota-{}", uuid::Uuid::new_v4()));
        let write = |rel: &str, n: usize| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![0u8; n]).unwrap();
        };
        write("acme/a.git/objects/pack/p.pack", 300);
        write("acme/a.git/hooks/sample", 5000);
        write("acme/b.git/objects/ab/cdef", 500);
        write("other/c.git/objects/pack/p.pack", 9000);
        let caps = SizeCaps::new(1000, 1200);
        // Hooks do not count. Repository a has 700 left, the tenant 400.
        assert_eq!(caps.room(&root, "acme", "a"), Room::Bytes(400));
        assert_eq!(caps.room(&root, "acme", "new"), Room::Bytes(400));
        assert_eq!(SizeCaps::new(300, 9999).room(&root, "acme", "b"), Room::Full(
            "push refused: the size cap is reached. This repository holds 500 of 300 bytes. This tenant holds 800 of 9999 bytes.\n".into()
        ));
        assert!(matches!(
            caps.room(&root, "other", "c"),
            Room::Full(m) if m.contains("9000 of 1000")
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_principal_over_the_burst_waits_and_others_do_not() {
        let limiter = PushLimiter::new(PushRate {
            burst: 2,
            per_minute: 1,
        });
        assert!(limiter.check("agent:a").is_none());
        assert!(limiter.check("agent:a").is_none());
        let (secs, message) = limiter.check("agent:a").expect("over the burst");
        assert!((59..=60).contains(&secs), "{secs}");
        assert!(message.contains("Retry after"), "{message}");
        assert!(limiter.check("agent:b").is_none());
    }
}

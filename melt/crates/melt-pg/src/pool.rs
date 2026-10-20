//! A small blocking connection pool, and the three-role pool set the blueprint requires.
//! Blueprint: DATA-P-001, DATA-C-002, IMPL-DATA-RS-004.

use crate::conn::{ConnectOptions, Connection, PgError};
use crate::grants::Grants;
use crate::tls::TlsConfig;
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

struct State {
    idle: VecDeque<Connection>,
    /// Idle plus checked out. Never above `max`.
    open: usize,
}

struct Shared {
    options: ConnectOptions,
    tls: Option<TlsConfig>,
    max: usize,
    /// The rights the role holds, as the caller declares them. `Pools` compares them.
    grants: Grants,
    state: Mutex<State>,
    freed: Condvar,
}

#[derive(Clone)]
pub struct Pool(Arc<Shared>);

pub struct Pooled {
    conn: Option<Connection>,
    pool: Arc<Shared>,
}

impl Pool {
    /// Connections open lazily. `max` must be at least 1.
    pub fn new(options: ConnectOptions, max: usize) -> Pool {
        Self::build(options, None, max, Grants::new())
    }

    /// A pool that declares the rights its role holds on each table. Two pools may share a database when these differ.
    pub fn with_grants(options: ConnectOptions, max: usize, grants: Grants) -> Pool {
        Self::build(options, None, max, grants)
    }

    /// A pool whose every connection uses TLS, verified against `tls`.
    pub fn with_tls(options: ConnectOptions, tls: TlsConfig, max: usize) -> Pool {
        Self::build(options, Some(tls), max, Grants::new())
    }

    fn build(options: ConnectOptions, tls: Option<TlsConfig>, max: usize, grants: Grants) -> Pool {
        assert!(max >= 1, "pool needs room for at least one connection");
        Pool(Arc::new(Shared {
            options,
            tls,
            max,
            grants,
            state: Mutex::new(State {
                idle: VecDeque::new(),
                open: 0,
            }),
            freed: Condvar::new(),
        }))
    }

    pub fn user(&self) -> &str {
        &self.0.options.user
    }

    pub fn grants(&self) -> &Grants {
        &self.0.grants
    }

    pub fn database(&self) -> &str {
        &self.0.options.database
    }

    /// Check out a connection, waiting up to `wait` if all `max` are in use.
    pub fn get(&self, wait: Duration) -> Result<Pooled, PgError> {
        let deadline = Instant::now().checked_add(wait);
        let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            while let Some(c) = st.idle.pop_front() {
                if !c.is_broken() && !c.idle_peer_closed() {
                    return Ok(Pooled {
                        conn: Some(c),
                        pool: self.0.clone(),
                    });
                }
                st.open -= 1;
            }
            if st.open < self.0.max {
                st.open += 1;
                drop(st);
                let opened = match &self.0.tls {
                    Some(tls) => Connection::connect_tls(&self.0.options, tls),
                    None => Connection::connect(&self.0.options),
                };
                return match opened {
                    Ok(c) => Ok(Pooled {
                        conn: Some(c),
                        pool: self.0.clone(),
                    }),
                    Err(e) => {
                        let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                        st.open -= 1;
                        self.0.freed.notify_one();
                        Err(e)
                    }
                };
            }
            if let Some(deadline) = deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(PgError::Protocol(
                        "timed out waiting for a pooled connection".into(),
                    ));
                }
                st = self
                    .0
                    .freed
                    .wait_timeout(st, left)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            } else {
                st = self.0.freed.wait(st).unwrap_or_else(|p| p.into_inner());
            }
        }
    }

    /// `get` on the blocking thread pool, so an async task never parks a runtime worker while it waits for a slot.
    /// It must be awaited inside a tokio runtime.
    pub async fn get_async(&self, wait: Duration) -> Result<Pooled, PgError> {
        let pool = self.clone();
        tokio::task::spawn_blocking(move || pool.get(wait))
            .await
            .map_err(|e| PgError::Protocol(format!("pool checkout task failed: {e}")))?
    }

    /// Connections currently open, idle or in use.
    pub fn open(&self) -> usize {
        self.0.state.lock().unwrap_or_else(|p| p.into_inner()).open
    }
}

impl Deref for Pooled {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("connection present until drop")
    }
}

impl DerefMut for Pooled {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("connection present until drop")
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        let Some(mut c) = self.conn.take() else {
            return;
        };
        let reusable = c.ready_for_reuse();
        let mut st = self.pool.state.lock().unwrap_or_else(|p| p.into_inner());
        if !reusable {
            st.open -= 1;
        } else {
            st.idle.push_back(c);
        }
        self.pool.freed.notify_one();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PoolSetError {
    /// Two pools share a role, or share a database with the same grants. The blueprint forbids both.
    NotSeparated(&'static str),
}

/// One pool per blueprint role: `app_rw`, `analytics_w`, `audit_w`. A database may hold several of them when their
/// grants differ, such as an evaluator that reads and an app that writes.
pub struct Pools {
    pub app: Pool,
    pub analytics: Pool,
    pub audit: Pool,
}

impl Pools {
    pub fn new(app: Pool, analytics: Pool, audit: Pool) -> Result<Pools, PoolSetError> {
        let pools = [&app, &analytics, &audit];
        for (i, a) in pools.iter().enumerate() {
            for b in &pools[i + 1..] {
                if a.user() == b.user() {
                    return Err(PoolSetError::NotSeparated("two pools use the same role"));
                }
                if a.database() == b.database() && a.grants() == b.grants() {
                    return Err(PoolSetError::NotSeparated(
                        "two pools use the same database with the same grants",
                    ));
                }
            }
        }
        Ok(Pools {
            app,
            analytics,
            audit,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grants::Rights;
    use melt_core::Redacted;

    fn pool(user: &str, db: &str) -> Pool {
        Pool::new(
            ConnectOptions {
                host: "127.0.0.1".into(),
                port: 1,
                user: user.into(),
                password: Redacted::new("x".into()),
                database: db.into(),
                timeout: None,
                statement_timeout: None,
            },
            2,
        )
    }

    #[test]
    fn pool_set_requires_separate_roles_and_databases() {
        assert!(Pools::new(
            pool("app_rw", "a"),
            pool("analytics_w", "b"),
            pool("audit_w", "c")
        )
        .is_ok());
        assert_eq!(
            Pools::new(
                pool("app_rw", "a"),
                pool("app_rw", "b"),
                pool("audit_w", "c")
            )
            .err(),
            Some(PoolSetError::NotSeparated("two pools use the same role"))
        );
        assert_eq!(
            Pools::new(
                pool("app_rw", "a"),
                pool("analytics_w", "a"),
                pool("audit_w", "c")
            )
            .err(),
            Some(PoolSetError::NotSeparated(
                "two pools use the same database with the same grants"
            ))
        );
    }

    fn granted(user: &str, db: &str, table: &str, rights: Rights) -> Pool {
        let grants = Grants::from([(table.to_string(), rights)]);
        Pool::with_grants(
            ConnectOptions {
                host: "127.0.0.1".into(),
                port: 1,
                user: user.into(),
                password: Redacted::new("x".into()),
                database: db.into(),
                timeout: None,
                statement_timeout: None,
            },
            2,
            grants,
        )
    }

    #[test]
    fn several_roles_may_share_a_database_when_their_grants_differ() {
        let shared = |a: &str, b: &str| {
            Pools::new(
                granted("app_rw", "app", "orders", Rights::ReadWrite),
                granted(a, "app", "snapshot", Rights::ReadOnly),
                granted(b, "audit", "events", Rights::InsertOnly),
            )
        };
        assert!(shared("evaluator", "other").is_ok());
        // The same database and the same grants are still two copies of one role.
        let same = Pools::new(
            granted("app_rw", "app", "orders", Rights::ReadWrite),
            granted("evaluator", "app", "orders", Rights::ReadWrite),
            pool("audit_w", "audit"),
        );
        assert_eq!(
            same.err(),
            Some(PoolSetError::NotSeparated(
                "two pools use the same database with the same grants"
            ))
        );
    }

    #[test]
    fn a_pool_reports_the_grants_it_was_built_with() {
        let p = granted("app_rw", "app", "history", Rights::InsertOnly);
        assert_eq!(p.grants().get("history"), Some(&Rights::InsertOnly));
        assert!(pool("app_rw", "app").grants().is_empty());
    }

    #[test]
    fn failed_connect_frees_its_slot() {
        let p = pool("u", "d"); // port 1 refuses connections
        assert!(p.get(Duration::from_millis(50)).is_err());
        assert_eq!(p.open(), 0);
        assert!(p.get(Duration::from_millis(50)).is_err());
        assert_eq!(p.open(), 0);
    }
}

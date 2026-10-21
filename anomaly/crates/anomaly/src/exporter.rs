//! The buffered exporter (blueprint OBS-D-001, OBS-D-004, OBS-T-007).
//!
//! `submit` never blocks the application and never grows memory without bound. Rows wait in a bounded
//! queue and a background thread writes them in batches when the batch size is reached, when the interval
//! passes, on `flush`, and on shutdown. If the queue is full the oldest row is dropped and counted.
//! If a write fails the rows go back to the front of the queue for the next attempt.
//!
//! The queue and the writer thread are the same for every destination. A [`Sink`] is where a batch goes:
//! the episodes [`Store`] in Postgres, or an OTLP/HTTP endpoint through [`crate::otlp::OtlpHttp`].
//!
//! The disable guard builds no store and no thread, so it writes zero rows (OBS-D-004).

use crate::model::Row;
use crate::store::{Store, Written};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub struct ExporterConfig {
    /// Rows held in memory. Older rows are dropped past this.
    pub capacity: usize,
    /// Rows per write.
    pub batch: usize,
    /// Longest a row waits before a write is attempted.
    pub interval: Duration,
}

impl Default for ExporterConfig {
    fn default() -> Self {
        ExporterConfig {
            capacity: 10_000,
            batch: 500,
            interval: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    pub submitted: u64,
    pub written_spans: u64,
    pub written_logs: u64,
    pub written_metrics: u64,
    /// Rows dropped because the queue was full or the exporter shut down with rows it could not write.
    pub dropped: u64,
    /// Rows refused by validation.
    pub rejected: u64,
    pub flush_errors: u64,
}

#[derive(Default)]
struct Counters {
    submitted: AtomicU64,
    written_spans: AtomicU64,
    written_logs: AtomicU64,
    written_metrics: AtomicU64,
    dropped: AtomicU64,
    rejected: AtomicU64,
    flush_errors: AtomicU64,
}

struct State {
    queue: VecDeque<Row>,
    /// Rows taken by the writer and not yet confirmed written or requeued.
    in_flight: usize,
    flush_requested: bool,
    shutdown: bool,
}

struct Shared {
    state: Mutex<State>,
    wake_writer: Condvar,
    drained: Condvar,
    counters: Counters,
    cfg: ExporterConfig,
}

/// What became of one batch handed to a [`Sink`].
///
/// `retry` holds the rows the sink did not accept and that should be offered again. It is empty when
/// everything was either written or rejected. `error` is set when the attempt failed; the exporter counts it
/// as a flush error and backs off before the next batch.
#[derive(Debug, Default)]
pub struct Delivery {
    pub written: Written,
    /// Rows the sink refused for good: invalid rows, or rows a receiver will never accept.
    pub rejected: usize,
    pub retry: Vec<Row>,
    pub error: Option<String>,
}

impl Delivery {
    /// Nothing was accepted. Every row goes back to the queue.
    pub fn failed(rows: Vec<Row>, error: impl Into<String>) -> Delivery {
        Delivery {
            retry: rows,
            error: Some(error.into()),
            ..Delivery::default()
        }
    }
}

/// Where a batch goes. The sink validates and scrubs the rows it is given.
pub trait Sink: Send + 'static {
    fn write(&self, rows: Vec<Row>) -> Delivery;
}

impl Sink for Store {
    fn write(&self, rows: Vec<Row>) -> Delivery {
        match Store::write(self, &rows) {
            Ok((written, rejected)) => Delivery {
                written,
                rejected,
                ..Delivery::default()
            },
            Err(e) => Delivery::failed(rows, e.to_string()),
        }
    }
}

pub struct Exporter {
    shared: Option<Arc<Shared>>,
    handle: Option<JoinHandle<()>>,
}

impl Exporter {
    /// Buffer rows for the episodes store in Postgres.
    pub fn start(store: Store, cfg: ExporterConfig) -> Exporter {
        Exporter::start_with(store, cfg)
    }

    /// Buffer rows for any sink, such as an OTLP/HTTP endpoint.
    pub fn start_with(sink: impl Sink, cfg: ExporterConfig) -> Exporter {
        let capacity = cfg.capacity.max(1);
        let cfg = ExporterConfig {
            capacity,
            batch: cfg.batch.clamp(1, crate::store::MAX_BATCH).min(capacity),
            ..cfg
        };
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                in_flight: 0,
                flush_requested: false,
                shutdown: false,
            }),
            wake_writer: Condvar::new(),
            drained: Condvar::new(),
            counters: Counters::default(),
            cfg,
        });
        let worker = shared.clone();
        let handle = std::thread::Builder::new()
            .name("melt-telemetry-exporter".into())
            .spawn(move || run(&worker, &sink))
            .expect("spawn exporter thread");
        Exporter {
            shared: Some(shared),
            handle: Some(handle),
        }
    }

    /// An exporter that accepts and discards everything. No store, no thread.
    pub fn disabled() -> Exporter {
        Exporter {
            shared: None,
            handle: None,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.shared.is_some()
    }

    /// Queue a row. Never blocks on the database. Returns false if the row displaced an older one or was discarded.
    pub fn submit(&self, row: Row) -> bool {
        let Some(sh) = &self.shared else { return false };
        sh.counters.submitted.fetch_add(1, Ordering::Relaxed);
        let mut st = sh.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            sh.counters.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let mut kept_all = true;
        if st.queue.len() >= sh.cfg.capacity {
            st.queue.pop_front();
            sh.counters.dropped.fetch_add(1, Ordering::Relaxed);
            kept_all = false;
        }
        st.queue.push_back(row);
        if st.queue.len() >= sh.cfg.batch {
            sh.wake_writer.notify_one();
        }
        kept_all
    }

    /// Ask the writer to write everything queued now, and wait up to `wait` for it to finish.
    /// Returns true if the queue drained.
    pub fn flush(&self, wait: Duration) -> bool {
        let Some(sh) = &self.shared else { return true };
        let deadline = Instant::now() + wait;
        let mut st = sh.state.lock().unwrap_or_else(|p| p.into_inner());
        st.flush_requested = true;
        sh.wake_writer.notify_one();
        while !(st.queue.is_empty() && st.in_flight == 0) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            st = sh
                .drained
                .wait_timeout(st, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        true
    }

    pub fn stats(&self) -> Stats {
        let Some(sh) = &self.shared else {
            return Stats::default();
        };
        let c = &sh.counters;
        Stats {
            submitted: c.submitted.load(Ordering::Relaxed),
            written_spans: c.written_spans.load(Ordering::Relaxed),
            written_logs: c.written_logs.load(Ordering::Relaxed),
            written_metrics: c.written_metrics.load(Ordering::Relaxed),
            dropped: c.dropped.load(Ordering::Relaxed),
            rejected: c.rejected.load(Ordering::Relaxed),
            flush_errors: c.flush_errors.load(Ordering::Relaxed),
        }
    }

    /// Stop accepting rows, write what is queued, and join the writer.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if let Some(sh) = &self.shared {
            let mut st = sh.state.lock().unwrap_or_else(|p| p.into_inner());
            st.shutdown = true;
            sh.wake_writer.notify_one();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Exporter {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(sh: &Shared, sink: &dyn Sink) {
    let mut failures_in_a_row = 0u32;
    loop {
        let batch: Vec<Row> = {
            let mut st = sh.state.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                let due = st.queue.len() >= sh.cfg.batch || st.flush_requested || st.shutdown;
                if due && !st.queue.is_empty() {
                    break;
                }
                if st.shutdown || (st.flush_requested && st.queue.is_empty()) {
                    st.flush_requested = false;
                    sh.drained.notify_all();
                    if st.shutdown {
                        return;
                    }
                }
                let (guard, timeout) = sh
                    .wake_writer
                    .wait_timeout(st, sh.cfg.interval)
                    .unwrap_or_else(|p| p.into_inner());
                st = guard;
                if timeout.timed_out() && !st.queue.is_empty() {
                    break;
                }
            }
            let n = st.queue.len().min(sh.cfg.batch);
            let batch: Vec<Row> = st.queue.drain(..n).collect();
            st.in_flight += batch.len();
            batch
        };

        let taken = batch.len();
        let delivery = sink.write(batch);
        let mut st = sh.state.lock().unwrap_or_else(|p| p.into_inner());
        st.in_flight -= taken;
        sh.counters
            .written_spans
            .fetch_add(delivery.written.spans as u64, Ordering::Relaxed);
        sh.counters
            .written_logs
            .fetch_add(delivery.written.logs as u64, Ordering::Relaxed);
        sh.counters
            .written_metrics
            .fetch_add(delivery.written.metrics as u64, Ordering::Relaxed);
        sh.counters
            .rejected
            .fetch_add(delivery.rejected as u64, Ordering::Relaxed);
        if delivery.error.is_none() && delivery.retry.is_empty() {
            failures_in_a_row = 0;
        } else {
            sh.counters.flush_errors.fetch_add(1, Ordering::Relaxed);
            failures_in_a_row += 1;
            if st.shutdown {
                // An unavailable sink cannot drain the rest of the queue during shutdown.
                sh.counters.dropped.fetch_add(
                    (delivery.retry.len() + st.queue.len()) as u64,
                    Ordering::Relaxed,
                );
                st.queue.clear();
                sh.drained.notify_all();
                return;
            }
            // Requeue at the front, then drop the oldest rows if that overfills the queue.
            for row in delivery.retry.into_iter().rev() {
                st.queue.push_front(row);
            }
            while st.queue.len() > sh.cfg.capacity {
                st.queue.pop_front();
                sh.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        if st.queue.is_empty() && st.in_flight == 0 {
            sh.drained.notify_all();
        }
        let backoff = failures_in_a_row.min(6);
        drop(st);
        if backoff > 0 {
            std::thread::sleep(Duration::from_millis(100 * u64::from(backoff)));
        }
    }
}

//! What a container used, read back from its cgroup v2 files. The reader and the periodic [`Sampler`] moved into
//! fastenv with the launcher (`fastenv::launcher::sampler`, feature `fastenv-launcher-from-melt`), with their tests.
//! This module re-exports them for the legacy launcher, unchanged. The tests left here check what stays in Melt:
//! the lifecycle span of `telemetry.rs` that carries the usage summary on `stop`, and when sampling is off.
//! Design: `docs/design/telemetry.md`, section The runtime.

pub(crate) use fastenv::launcher::sampler::{Sampler, Usage};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{SpanSink, Telemetry, TelemetryConfig};
    use anomaly::conventions::{self as conv, check_span, report};
    use anomaly::model::{MetricRow, SpanRow};
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Default)]
    struct Collect {
        spans: Mutex<Vec<SpanRow>>,
        metrics: Mutex<Vec<MetricRow>>,
    }

    impl SpanSink for Collect {
        fn emit(&self, span: SpanRow) {
            self.spans.lock().unwrap().push(span);
        }
        fn emit_metric(&self, metric: MetricRow) {
            self.metrics.lock().unwrap().push(metric);
        }
    }

    /// A fake cgroup directory under `~/tmp`, with the files a kernel gives a container.
    fn fake_cgroup(tag: &str) -> PathBuf {
        let home = std::env::var_os("HOME").expect("HOME");
        let d = PathBuf::from(home)
            .join("tmp")
            .join(format!("usage-unit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let w = |f: &str, t: &str| fs::write(d.join(f), t).unwrap();
        w(
            "cpu.stat",
            "usage_usec 1500000\nuser_usec 1000000\nsystem_usec 500000\nnr_periods 40\nnr_throttled 12\nthrottled_usec 250000\n",
        );
        w("memory.current", "52428800\n");
        w("memory.peak", "73400320\n");
        w("memory.events", "low 0\nhigh 0\nmax 3\noom 1\noom_kill 1\n");
        w(
            "io.stat",
            "8:0 rbytes=4096 wbytes=8192 rios=1 wios=2 dbytes=0 dios=0\n8:16 rbytes=1000 wbytes=2000 rios=1 wios=1 dbytes=0 dios=0\n",
        );
        w("pids.current", "4\n");
        w("pids.peak", "9\n");
        d
    }

    fn config(sink: &Arc<Collect>, interval: Duration) -> TelemetryConfig {
        TelemetryConfig::new(sink.clone(), "acme", "shop").with_sample_interval(interval)
    }

    fn stop_span(sink: &Arc<Collect>, usage: Usage) -> SpanRow {
        let tel = Telemetry::new(config(sink, Duration::ZERO));
        let mut span = tel.span("stop", None).service("web").container("web-1");
        span.set_usage(Some(usage));
        span.finish(None, anomaly::code_function!());
        let row = sink.spans.lock().unwrap().pop().unwrap();
        let problems = check_span(&row);
        assert!(problems.is_empty(), "{}", report(&problems));
        row
    }

    #[test]
    fn a_stopped_workload_span_carries_the_whole_usage_summary() {
        let dir = fake_cgroup("summary");
        let u = Usage::read(&dir);
        assert!(u.missing.is_empty(), "{:?}", u.missing);
        let row = stop_span(&Arc::new(Collect::default()), u);
        let a = &row.attributes;
        assert_eq!(a[conv::CONTAINER_CPU_USAGE_USEC], 1_500_000);
        assert_eq!(a[conv::CONTAINER_CPU_THROTTLED_USEC], 250_000);
        assert_eq!(a[conv::CONTAINER_MEMORY_PEAK_BYTES], 73_400_320);
        assert_eq!(a[conv::CONTAINER_MEMORY_OOM_KILLS], 1);
        assert_eq!(a[conv::CONTAINER_IO_READ_BYTES], 5096);
        assert_eq!(a[conv::CONTAINER_IO_WRITE_BYTES], 10192);
        assert_eq!(a[conv::CONTAINER_PIDS_PEAK], 9);
        assert!(a.get(conv::CONTAINER_USAGE_MISSING).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_file_is_named_in_the_span_and_the_other_values_remain() {
        let dir = fake_cgroup("missing");
        fs::remove_file(dir.join("memory.peak")).unwrap();
        let row = stop_span(&Arc::new(Collect::default()), Usage::read(&dir));
        let a = &row.attributes;
        assert_eq!(a[conv::CONTAINER_USAGE_MISSING], json!(["memory.peak"]));
        assert!(a.get(conv::CONTAINER_MEMORY_PEAK_BYTES).is_none());
        assert_eq!(a[conv::CONTAINER_CPU_USAGE_USEC], 1_500_000);
        assert_eq!(a[conv::CONTAINER_MEMORY_OOM_KILLS], 1);
        assert_eq!(a[conv::CONTAINER_IO_WRITE_BYTES], 10192);
        assert_eq!(a[conv::CONTAINER_PIDS_PEAK], 9);
        // A cgroup that is gone entirely names every file and still does not fail.
        let gone = Usage::read(&dir.join("gone"));
        assert_eq!(gone.missing.len(), 7);
        let row = stop_span(&Arc::new(Collect::default()), gone);
        assert!(row.attributes[conv::CONTAINER_USAGE_MISSING]
            .as_array()
            .is_some_and(|m| m.len() == 7));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sampling_is_off_for_a_zero_interval_and_for_a_container_with_no_cgroup() {
        let dir = fake_cgroup("off");
        let off = Telemetry::new(
            TelemetryConfig::new(Arc::new(Collect::default()), "acme", "shop")
                .with_sample_interval(Duration::ZERO),
        );
        assert!(off.sampler(&dir, "web", "web-1", None).is_none());
        let on = Telemetry::new(
            TelemetryConfig::new(Arc::new(Collect::default()), "acme", "shop")
                .with_sample_interval(Duration::from_millis(5)),
        );
        assert!(on.sampler(Path::new(""), "web", "web-1", None).is_none());
        let s = on.sampler(&dir, "web", "web-1", None);
        assert!(s.is_some());
        drop(s);
        let _ = fs::remove_dir_all(dir);
    }
}

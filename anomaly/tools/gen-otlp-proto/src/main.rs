//! Generates anomaly's OTLP message types from the vendored, pinned .proto files.
//!
//! Usage: `gen-otlp-proto <crate dir> <out dir>`. The crate dir is `anomaly/crates/anomaly`. The protos are read
//! from `<crate dir>/proto`. The Rust files are written to `<out dir>`, normally `<crate dir>/src/proto`.
//! `anomaly/scripts/otlp-proto.sh` wraps it and pins the result.
//!
//! The serde attributes follow opentelemetry-proto 0.33.0's own build (`tests/grpc_build.rs`, Apache-2.0). They
//! give the OTLP JSON mapping: camelCase keys, hex trace and span ids, and 64-bit times as decimal strings.
//! The receiver decodes exactly what it decoded when it used that crate.
//! One addition is anomaly's own. Fields that anomaly's rows never carry are left out of the JSON when they hold
//! their default value. The proto3 JSON mapping reads a missing field as its default, so this changes no meaning.
//! It keeps the export equal to the hand-built JSON it replaced.

use std::path::PathBuf;

const PROTOS: &[&str] = &[
    "opentelemetry/proto/common/v1/common.proto",
    "opentelemetry/proto/resource/v1/resource.proto",
    "opentelemetry/proto/trace/v1/trace.proto",
    "opentelemetry/proto/collector/trace/v1/trace_service.proto",
    "opentelemetry/proto/logs/v1/logs.proto",
    "opentelemetry/proto/collector/logs/v1/logs_service.proto",
    "opentelemetry/proto/metrics/v1/metrics.proto",
    "opentelemetry/proto/collector/metrics/v1/metrics_service.proto",
];

/// Messages that take missing JSON fields as their defaults. The list is opentelemetry-proto's, for traces and
/// logs. An enum cannot carry `serde(default)`, so the attribute is not applied to every type.
const DEFAULT_ON_INPUT: &[&str] = &[
    "collector.trace.v1.ExportTraceServiceRequest",
    "collector.logs.v1.ExportLogsServiceRequest",
    "collector.trace.v1.ExportTracePartialSuccess",
    "collector.logs.v1.ExportLogsPartialSuccess",
    "trace.v1.Span",
    "trace.v1.Span.Link",
    "trace.v1.ScopeSpans",
    "trace.v1.ResourceSpans",
    "common.v1.InstrumentationScope",
    "resource.v1.Resource",
    "trace.v1.Span.Event",
    "trace.v1.Status",
    "logs.v1.LogRecord",
    "logs.v1.ScopeLogs",
    "logs.v1.ResourceLogs",
    "collector.metrics.v1.ExportMetricsServiceRequest",
    "collector.metrics.v1.ExportMetricsPartialSuccess",
    "metrics.v1.ResourceMetrics",
    "metrics.v1.ScopeMetrics",
    "metrics.v1.Metric",
    "metrics.v1.Gauge",
    "metrics.v1.Sum",
    "metrics.v1.Histogram",
    "metrics.v1.NumberDataPoint",
    "metrics.v1.HistogramDataPoint",
    "metrics.v1.Exemplar",
];

/// Ids that are bytes in protobuf and lowercase hex in OTLP JSON.
const HEX_IDS: &[&str] = &[
    "trace.v1.Span.trace_id",
    "trace.v1.Span.span_id",
    "trace.v1.Span.parent_span_id",
    "trace.v1.Span.Link.trace_id",
    "trace.v1.Span.Link.span_id",
    "logs.v1.LogRecord.span_id",
    "logs.v1.LogRecord.trace_id",
    "metrics.v1.Exemplar.span_id",
    "metrics.v1.Exemplar.trace_id",
];

/// 64-bit times that OTLP JSON carries as decimal strings. Numbers are accepted on input too.
const U64_AS_STRING: &[&str] = &[
    "trace.v1.Span.start_time_unix_nano",
    "trace.v1.Span.end_time_unix_nano",
    "trace.v1.Span.Event.time_unix_nano",
    "logs.v1.LogRecord.time_unix_nano",
    "logs.v1.LogRecord.observed_time_unix_nano",
    "metrics.v1.NumberDataPoint.start_time_unix_nano",
    "metrics.v1.NumberDataPoint.time_unix_nano",
    "metrics.v1.HistogramDataPoint.start_time_unix_nano",
    "metrics.v1.HistogramDataPoint.time_unix_nano",
    "metrics.v1.HistogramDataPoint.count",
    "metrics.v1.Exemplar.time_unix_nano",
];

/// Signed 64-bit integers (`as_int`) that OTLP JSON carries as decimal strings.
const I64_AS_STRING: &[&str] = &["metrics.v1.NumberDataPoint.value.as_int", "metrics.v1.Exemplar.value.as_int"];

/// Oneofs that OTLP JSON flattens into the message, so JSON reads {"gauge": {...}}.
const FLATTEN_ONEOF: &[&str] = &[
    "metrics.v1.Metric.data",
    "metrics.v1.NumberDataPoint.value",
    "metrics.v1.Exemplar.value",
];

/// Fields that anomaly's rows never carry. They are left out of the JSON while they hold their default.
const OMIT_WHEN_DEFAULT: &[&str] = &[
    "trace.v1.ResourceSpans.schema_url",
    "trace.v1.ScopeSpans.schema_url",
    "trace.v1.Span.trace_state",
    "trace.v1.Span.parent_span_id",
    "trace.v1.Span.flags",
    "trace.v1.Span.dropped_attributes_count",
    "trace.v1.Span.dropped_events_count",
    "trace.v1.Span.links",
    "trace.v1.Span.dropped_links_count",
    "trace.v1.Span.Event.dropped_attributes_count",
    "trace.v1.Status.message",
    "logs.v1.ResourceLogs.schema_url",
    "logs.v1.ScopeLogs.schema_url",
    "logs.v1.LogRecord.observed_time_unix_nano",
    "logs.v1.LogRecord.flags",
    "logs.v1.LogRecord.trace_id",
    "logs.v1.LogRecord.span_id",
    "logs.v1.LogRecord.dropped_attributes_count",
    "logs.v1.LogRecord.event_name",
    "common.v1.InstrumentationScope.version",
    "common.v1.InstrumentationScope.attributes",
    "common.v1.InstrumentationScope.dropped_attributes_count",
    "resource.v1.Resource.dropped_attributes_count",
    "resource.v1.Resource.entity_refs",
];

const SER: &str = "crate::proto::serializers";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [crate_dir, out_dir] = args.as_slice() else {
        eprintln!("usage: gen-otlp-proto <crate dir> <out dir>");
        std::process::exit(2);
    };
    let include = PathBuf::from(crate_dir).join("proto");
    let protos: Vec<PathBuf> = PROTOS.iter().map(|p| include.join(p)).collect();
    std::fs::create_dir_all(out_dir).expect("create the output directory");

    let mut cfg = prost_build::Config::new();
    cfg.out_dir(out_dir)
        .type_attribute(".", "#[derive(serde::Serialize, serde::Deserialize)]")
        .type_attribute(".", "#[serde(rename_all = \"camelCase\")]");
    for path in DEFAULT_ON_INPUT {
        cfg.type_attribute(path, "#[serde(default)]");
    }
    for path in HEX_IDS {
        cfg.field_attribute(
            path,
            format!("#[serde(serialize_with = \"{SER}::serialize_to_hex_string\", deserialize_with = \"{SER}::deserialize_from_hex_string\")]"),
        );
    }
    for path in U64_AS_STRING {
        cfg.field_attribute(
            path,
            format!("#[serde(serialize_with = \"{SER}::serialize_u64_to_string\", deserialize_with = \"{SER}::deserialize_string_to_u64\")]"),
        );
    }
    for path in I64_AS_STRING {
        cfg.field_attribute(
            path,
            format!("#[serde(serialize_with = \"{SER}::serialize_i64_to_string\", deserialize_with = \"{SER}::deserialize_string_to_i64\")]"),
        );
    }
    for path in FLATTEN_ONEOF {
        cfg.field_attribute(path, "#[serde(flatten)]");
    }
    cfg.field_attribute(
        "metrics.v1.HistogramDataPoint.bucket_counts",
        format!("#[serde(serialize_with = \"{SER}::serialize_u64_vec_to_strings\", deserialize_with = \"{SER}::deserialize_strings_to_u64_vec\")]"),
    );
    // A profiles-only field of KeyValue. Traces and logs keep their JSON shape: zero is omitted, absent is zero.
    cfg.field_attribute(
        "common.v1.KeyValue.key_strindex",
        format!("#[serde(default, skip_serializing_if = \"{SER}::is_default\")]"),
    );
    // The oneof inside AnyValue is flattened, so JSON reads {"intValue": "7"}, not {"value": {...}}.
    cfg.field_attribute(
        "common.v1.AnyValue.value",
        format!("#[serde(flatten, serialize_with = \"{SER}::serialize_to_value\", deserialize_with = \"{SER}::deserialize_from_value\")]"),
    );
    for path in OMIT_WHEN_DEFAULT {
        cfg.field_attribute(
            path,
            format!("#[serde(skip_serializing_if = \"{SER}::is_default\")]"),
        );
    }
    cfg.compile_protos(&protos, &[include])
        .expect("prost-build compiles the vendored protos");
}

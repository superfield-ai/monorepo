//! The OTLP wire messages for traces and logs. prost-build generates them from the OpenTelemetry project's .proto
//! files, which are vendored and pinned under `proto/`. `prost` encodes and decodes the protobuf form. serde gives
//! the OTLP JSON mapping. Nothing here is a hand-written codec.
//!
//! The generated files under `src/proto/` are never edited by hand. `anomaly/scripts/otlp-proto.sh generate`
//! writes them. `anomaly/scripts/otlp-proto.sh check` fails when they or the protos change without it.
//! No OpenTelemetry crate is linked. `opentelemetry-proto` always pulls in `opentelemetry` and `opentelemetry_sdk`,
//! and an application-layer SDK is refused (docs/engineering-strategy.md, "Buy versus build", step 4).

/// The services' request and response messages.
pub mod collector {
    pub mod logs {
        #[allow(clippy::all)]
        pub mod v1 {
            include!("proto/opentelemetry.proto.collector.logs.v1.rs");
        }
    }
    pub mod metrics {
        #[allow(clippy::all)]
        pub mod v1 {
            include!("proto/opentelemetry.proto.collector.metrics.v1.rs");
        }
    }
    pub mod trace {
        #[allow(clippy::all)]
        pub mod v1 {
            include!("proto/opentelemetry.proto.collector.trace.v1.rs");
        }
    }
}

/// Attribute values, key/value lists, and the instrumentation scope.
pub mod common {
    #[allow(clippy::all)]
    pub mod v1 {
        include!("proto/opentelemetry.proto.common.v1.rs");
    }
}

/// Metrics: gauge, sum and histogram points with their exemplars.
pub mod metrics {
    #[allow(clippy::all)]
    pub mod v1 {
        include!("proto/opentelemetry.proto.metrics.v1.rs");
    }
}

/// Log records.
pub mod logs {
    #[allow(clippy::all)]
    pub mod v1 {
        include!("proto/opentelemetry.proto.logs.v1.rs");
    }
}

/// The resource a span or log came from.
pub mod resource {
    #[allow(clippy::all)]
    pub mod v1 {
        include!("proto/opentelemetry.proto.resource.v1.rs");
    }
}

/// Spans, span events, links, and status.
pub mod trace {
    #[allow(clippy::all)]
    pub mod v1 {
        include!("proto/opentelemetry.proto.trace.v1.rs");
    }
}

/// The serde functions the generated messages name for the OTLP JSON mapping
/// (<https://opentelemetry.io/docs/specs/otlp/#json-protobuf-encoding>). They are taken from opentelemetry-proto
/// 0.33.0 (`src/proto.rs`, Apache-2.0), the code the receiver decoded JSON with before. Only the encoders changed:
/// hex and base64 come from the `hex` and `base64` crates.
pub(crate) mod serializers {
    use super::common::v1::any_value::{self, Value};
    use super::common::v1::{ArrayValue, KeyValueList};
    use base64::Engine as _;
    use serde::de::{self, Visitor};
    use serde::ser::SerializeMap;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::fmt;

    pub fn is_default<T>(value: &T) -> bool
    where
        T: Default + PartialEq,
    {
        value == &T::default()
    }

    /// Trace and span ids: bytes in protobuf, lowercase hex in JSON.
    pub fn serialize_to_hex_string<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&hex::encode(bytes))
    }

    pub fn deserialize_from_hex_string<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BytesVisitor;

        impl Visitor<'_> for BytesVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a string representing hex-encoded bytes")
            }

            fn visit_str<E>(self, value: &str) -> Result<Vec<u8>, E>
            where
                E: de::Error,
            {
                hex::decode(value).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(BytesVisitor)
    }

    /// The `AnyValue` oneof. A 64-bit integer travels as a decimal string and bytes as base64.
    pub fn serialize_to_value<S>(value: &Option<Value>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match &value {
            Some(Value::IntValue(i)) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("intValue", &i.to_string())?;
                map.end()
            }
            Some(Value::BytesValue(b)) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(
                    "bytesValue",
                    &base64::engine::general_purpose::STANDARD.encode(b),
                )?;
                map.end()
            }
            Some(value) => value.serialize(serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize_from_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ValueVisitor;

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum StringOrInt {
            Int(i64),
            String(String),
        }

        impl StringOrInt {
            fn get_int<'de, V>(&self) -> Result<i64, V::Error>
            where
                V: de::MapAccess<'de>,
            {
                match self {
                    Self::Int(val) => Ok(*val),
                    Self::String(val) => val.parse::<i64>().map_err(de::Error::custom),
                }
            }
        }

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = Option<Value>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a JSON object for AnyValue")
            }

            fn visit_map<V>(self, mut map: V) -> Result<Option<Value>, V::Error>
            where
                V: de::MapAccess<'de>,
            {
                let mut value: Option<any_value::Value> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "stringValue" => {
                            if let Some(s) = map.next_value::<Option<String>>()? {
                                value = Some(any_value::Value::StringValue(s));
                            }
                        }
                        "boolValue" => {
                            if let Some(b) = map.next_value::<Option<bool>>()? {
                                value = Some(any_value::Value::BoolValue(b));
                            }
                        }
                        "intValue" => {
                            if let Some(int_value) = map.next_value::<Option<StringOrInt>>()? {
                                value = Some(any_value::Value::IntValue(int_value.get_int::<V>()?));
                            }
                        }
                        "doubleValue" => {
                            if let Some(d) = map.next_value::<Option<f64>>()? {
                                value = Some(any_value::Value::DoubleValue(d));
                            }
                        }
                        "arrayValue" => {
                            if let Some(a) = map.next_value::<Option<ArrayValue>>()? {
                                value = Some(any_value::Value::ArrayValue(a));
                            }
                        }
                        "kvlistValue" => {
                            if let Some(kv) = map.next_value::<Option<KeyValueList>>()? {
                                value = Some(any_value::Value::KvlistValue(kv));
                            }
                        }
                        "bytesValue" => {
                            if let Some(encoded) = map.next_value::<Option<String>>()? {
                                let decoded = base64::engine::general_purpose::STANDARD
                                    .decode(encoded.as_bytes())
                                    .map_err(de::Error::custom)?;
                                value = Some(any_value::Value::BytesValue(decoded));
                            }
                        }
                        // Unknown keys are ignored, as the OTLP JSON mapping asks.
                        _ => continue,
                    }
                }
                // An AnyValue with no field set is valid and empty.
                Ok(value)
            }
        }

        deserializer.deserialize_map(ValueVisitor)
    }

    /// 64-bit times: a decimal string in JSON. A JSON number is accepted on input.
    pub fn serialize_u64_to_string<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize_string_to_u64<'de, D>(deserializer: D) -> Result<u64, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct U64Visitor;

        impl Visitor<'_> for U64Visitor {
            type Value = u64;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a u64 integer or a string containing a u64 integer")
            }

            fn visit_u64<E>(self, value: u64) -> Result<u64, E>
            where
                E: de::Error,
            {
                Ok(value)
            }

            fn visit_i64<E>(self, value: i64) -> Result<u64, E>
            where
                E: de::Error,
            {
                u64::try_from(value)
                    .map_err(|_| E::custom(format!("i64 value {value} is out of range for u64")))
            }

            fn visit_str<E>(self, value: &str) -> Result<u64, E>
            where
                E: de::Error,
            {
                value.parse::<u64>().map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_any(U64Visitor)
    }

    /// A signed 64-bit integer (`as_int`): a decimal string in JSON. A JSON number is accepted on input.
    pub fn serialize_i64_to_string<S>(value: &i64, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize_string_to_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct I64Visitor;

        impl Visitor<'_> for I64Visitor {
            type Value = i64;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an i64 integer or a string containing an i64 integer")
            }

            fn visit_i64<E>(self, value: i64) -> Result<i64, E>
            where
                E: de::Error,
            {
                Ok(value)
            }

            fn visit_u64<E>(self, value: u64) -> Result<i64, E>
            where
                E: de::Error,
            {
                i64::try_from(value)
                    .map_err(|_| E::custom(format!("u64 value {value} is out of range for i64")))
            }

            fn visit_str<E>(self, value: &str) -> Result<i64, E>
            where
                E: de::Error,
            {
                value.parse::<i64>().map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_any(I64Visitor)
    }

    /// Histogram bucket counts: each a decimal string in JSON, numbers accepted on input.
    pub fn serialize_u64_vec_to_strings<S>(values: &[u64], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(values.iter().map(|v| v.to_string()))
    }

    pub fn deserialize_strings_to_u64_vec<'de, D>(deserializer: D) -> Result<Vec<u64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct One(u64);
        impl<'de> Deserialize<'de> for One {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<One, D::Error> {
                deserialize_string_to_u64(d).map(One)
            }
        }
        let v: Vec<One> = Vec::deserialize(deserializer)?;
        Ok(v.into_iter().map(|One(n)| n).collect())
    }
}

//! The entity type registry and validated entity writes (DATA-D-002, DATA-D-003, IMPL-DATA-RS-008/009).
//!
//! A new type is a row in `entity_types`. Every entity write is validated against its type's JSON Schema
//! before it reaches the database. A type that declares sensitive properties cannot be written yet,
//! because field encryption arrives in M2 and plaintext PII must never be stored (DATA-T-002).

use crate::jsonschema::{Schema, SchemaError, Violation};
use melt_pg::{PgError, Pool};
use serde_json::Value;
use std::fmt;
use std::time::Duration;

#[derive(Debug)]
pub enum DataError {
    Pg(PgError),
    BadSchema(SchemaError),
    /// The entity does not satisfy its type's schema.
    Invalid(Vec<Violation>),
    UnknownType(String),
    /// The type has sensitive properties and field encryption is not available.
    EncryptionRequired(String),
    /// The stored row could not be read back as expected. Points at a corrupt registry.
    Corrupt(&'static str),
    BadInput(&'static str),
}

impl fmt::Display for DataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DataError::Pg(e) => write!(f, "{e}"),
            DataError::BadSchema(e) => write!(f, "bad schema: {}", e.0),
            DataError::Invalid(v) => write!(
                f,
                "invalid entity: {} violation(s), first at {:?}: {}",
                v.len(),
                v[0].path,
                v[0].message
            ),
            DataError::UnknownType(t) => write!(f, "unknown entity type {t:?}"),
            DataError::EncryptionRequired(t) => write!(
                f,
                "type {t:?} has sensitive properties and field encryption is not available"
            ),
            DataError::Corrupt(m) => write!(f, "corrupt registry: {m}"),
            DataError::BadInput(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for DataError {}

impl From<PgError> for DataError {
    fn from(e: PgError) -> Self {
        DataError::Pg(e)
    }
}

#[derive(Debug, PartialEq)]
pub struct Entity {
    pub id: String,
    pub entity_type: String,
    pub properties: Value,
    pub version: i64,
}

pub struct Registry {
    pool: Pool,
    wait: Duration,
}

impl Registry {
    /// `pool` connects as the app role to the app database.
    pub fn new(pool: Pool) -> Registry {
        Registry {
            pool,
            wait: Duration::from_secs(5),
        }
    }

    /// Create or replace a type. The schema is compiled first, so a schema melt cannot enforce is never stored.
    pub fn register_type(
        &self,
        name: &str,
        schema: &Value,
        sensitive: &[&str],
        kms_key_id: Option<&str>,
    ) -> Result<(), DataError> {
        if name.is_empty() || name.len() > 128 {
            return Err(DataError::BadInput("type name must be 1 to 128 characters"));
        }
        Schema::compile(schema).map_err(DataError::BadSchema)?;
        let schema_text = schema.to_string();
        let sensitive_text = Value::Array(
            sensitive
                .iter()
                .map(|s| Value::String((*s).to_string()))
                .collect(),
        )
        .to_string();
        let mut c = self.pool.get(self.wait)?;
        c.query(
            "insert into entity_types (type, schema, sensitive, kms_key_id)
             values ($1, $2::jsonb, array(select jsonb_array_elements_text($3::jsonb)), $4)
             on conflict (type) do update
               set schema = excluded.schema, sensitive = excluded.sensitive, kms_key_id = excluded.kms_key_id",
            &[Some(name), Some(&schema_text), Some(&sensitive_text), kms_key_id],
        )?;
        Ok(())
    }

    fn load_type(&self, name: &str) -> Result<(Schema, bool), DataError> {
        let mut c = self.pool.get(self.wait)?;
        let r = c.query(
            "select schema::text, cardinality(sensitive)::text from entity_types where type = $1",
            &[Some(name)],
        )?;
        let row = r
            .rows
            .first()
            .ok_or_else(|| DataError::UnknownType(name.to_string()))?;
        let schema_json =
            serde_json::from_str(row[0].as_deref().ok_or(DataError::Corrupt("null schema"))?)
                .map_err(|_| DataError::Corrupt("schema is not JSON"))?;
        let schema = Schema::compile(&schema_json).map_err(DataError::BadSchema)?;
        let has_sensitive = row[1].as_deref() != Some("0");
        Ok((schema, has_sensitive))
    }

    /// Validate `properties` against the type's schema and insert. Returns the new id.
    pub fn create(
        &self,
        entity_type: &str,
        properties: &Value,
        tenant_id: Option<&str>,
    ) -> Result<String, DataError> {
        let (schema, has_sensitive) = self.load_type(entity_type)?;
        if has_sensitive {
            return Err(DataError::EncryptionRequired(entity_type.to_string()));
        }
        let violations = schema.validate(properties);
        if !violations.is_empty() {
            return Err(DataError::Invalid(violations));
        }
        let text = properties.to_string();
        let mut c = self.pool.get(self.wait)?;
        let r = c.query("insert into entities (type, properties, tenant_id) values ($1, $2::jsonb, $3::uuid) returning id::text", &[Some(entity_type), Some(&text), tenant_id])?;
        r.rows
            .first()
            .and_then(|row| row[0].clone())
            .ok_or(DataError::Corrupt("insert returned no id"))
    }

    /// Replace an entity's properties. `expected_version` makes it an optimistic-lock update:
    /// it returns false if the row changed since it was read.
    pub fn update(
        &self,
        id: &str,
        properties: &Value,
        expected_version: i64,
    ) -> Result<bool, DataError> {
        let mut c = self.pool.get(self.wait)?;
        let t = c.query("select type from entities where id = $1::uuid", &[Some(id)])?;
        let entity_type = t
            .rows
            .first()
            .and_then(|r| r[0].clone())
            .ok_or_else(|| DataError::UnknownType(id.to_string()))?;
        drop(c);
        let (schema, has_sensitive) = self.load_type(&entity_type)?;
        if has_sensitive {
            return Err(DataError::EncryptionRequired(entity_type));
        }
        let violations = schema.validate(properties);
        if !violations.is_empty() {
            return Err(DataError::Invalid(violations));
        }
        let text = properties.to_string();
        let version = expected_version.to_string();
        let mut c = self.pool.get(self.wait)?;
        let r = c.query(
            "update entities set properties = $2::jsonb, version = version + 1, updated_at = now() where id = $1::uuid and version = $3::int",
            &[Some(id), Some(&text), Some(&version)],
        )?;
        Ok(r.affected() == Some(1))
    }

    pub fn get(&self, id: &str) -> Result<Option<Entity>, DataError> {
        let mut c = self.pool.get(self.wait)?;
        let r = c.query("select id::text, type, properties::text, version::text from entities where id = $1::uuid", &[Some(id)])?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        let col = |i: usize| row[i].as_deref().ok_or(DataError::Corrupt("null column"));
        Ok(Some(Entity {
            id: col(0)?.to_string(),
            entity_type: col(1)?.to_string(),
            properties: serde_json::from_str(col(2)?)
                .map_err(|_| DataError::Corrupt("properties are not JSON"))?,
            version: col(3)?
                .parse()
                .map_err(|_| DataError::Corrupt("bad version"))?,
        }))
    }
}

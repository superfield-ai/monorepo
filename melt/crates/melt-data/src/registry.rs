//! The entity type registry and validated entity writes (DATA-D-002, DATA-D-003, IMPL-DATA-RS-008/009).
//!
//! A new type is a row in `entity_types`. Every entity write is validated against its type's JSON Schema
//! before it reaches the database.
//!
//! Sensitive properties (DATA-D-001, DATA-D-005) are encrypted in this process before insert. The type's
//! `kms_key_id` names the key, the entity id and property name are authenticated context, and the stored
//! value is `{"$enc": "<envelope>"}`. Without a KMS, a type with sensitive properties cannot be written or
//! read, so plaintext PII is never stored (DATA-T-002). Encrypted properties are not searchable.
//!
//! `create` and `get` also run on a caller's transaction (`create_in_tx`, `get_in_tx`), so an app row and its entity
//! commit together. The pooled and transaction forms share one body each. A write on a caller's transaction stages
//! its audit entry in that transaction, so the entry is durable if and only if the write commits. A read audits
//! directly, before any property is fetched, because a read has happened whether or not the caller commits
//! (`docs/design/data.md`).
//!
//! Content too large to hold at once is stored in encrypted chunks and read as a stream ([`content`]).

pub mod content;

use crate::audit::{AuditError, AuditLog, Exec};
use crate::jsonschema::{Schema, SchemaError, Violation};
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_cred::kms::{Kms, KmsError};
use melt_pg::{PgError, Pool, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug)]
pub enum DataError {
    Pg(PgError),
    BadSchema(SchemaError),
    /// The entity does not satisfy its type's schema.
    Invalid(Vec<Violation>),
    UnknownType(String),
    /// No entity has this id, or it belongs to another tenant than the one asked for.
    NotFound,
    /// The type has sensitive properties and field encryption is not available.
    EncryptionRequired(String),
    /// The stored row could not be read back as expected. Points at a corrupt registry.
    Corrupt(&'static str),
    BadInput(&'static str),
    Kms(KmsError),
    /// The audit entry could not be written, so the access was refused. Nothing was read or changed.
    AuditUnavailable(AuditError),
    /// A chunk of stored content was missing or did not authenticate. Nothing from it or past it was yielded.
    Chunk {
        content_id: String,
        /// Counted from zero.
        index: u64,
        count: u64,
        fault: content::ChunkFault,
    },
    /// The caller's content stream failed. Nothing was stored.
    Source(std::io::Error),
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
            DataError::NotFound => f.write_str("no such entity"),
            DataError::EncryptionRequired(t) => write!(
                f,
                "type {t:?} has sensitive properties and field encryption is not available"
            ),
            DataError::Corrupt(m) => write!(f, "corrupt registry: {m}"),
            DataError::BadInput(m) => write!(f, "{m}"),
            DataError::Kms(e) => write!(f, "kms: {e}"),
            DataError::AuditUnavailable(e) => {
                write!(f, "access refused because it could not be audited: {e}")
            }
            DataError::Chunk {
                content_id,
                index,
                count,
                fault,
            } => write!(
                f,
                "content {content_id}: chunk at index {index} of {count} {fault}"
            ),
            DataError::Source(e) => write!(f, "content stream failed: {e}"),
        }
    }
}

impl std::error::Error for DataError {}

impl From<KmsError> for DataError {
    fn from(e: KmsError) -> Self {
        DataError::Kms(e)
    }
}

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
    /// The tenant the entity was created for, if any.
    pub tenant_id: Option<String>,
}

/// Who is asking, and why. Every registry call needs one, because every call is audited first.
#[derive(Debug, Clone)]
pub struct Accessor {
    pub id: String,
    pub kind: ActorKind,
    pub justification: Option<String>,
    /// Set when a worker acts for a person: the person the action is for (AUTH-D-004).
    pub on_behalf_of: Option<String>,
}

impl Accessor {
    pub fn user(id: &str, justification: Option<&str>) -> Accessor {
        Accessor {
            id: id.into(),
            kind: ActorKind::User,
            justification: justification.map(String::from),
            on_behalf_of: None,
        }
    }

    pub fn agent(id: &str, justification: Option<&str>) -> Accessor {
        Accessor {
            id: id.into(),
            kind: ActorKind::Agent,
            justification: justification.map(String::from),
            on_behalf_of: None,
        }
    }

    /// A worker acting for a person under a delegated token. Both are recorded (AUTH-D-004, WORKER-C-010).
    pub fn worker(worker_id: &str, on_behalf_of: &str, justification: Option<&str>) -> Accessor {
        Accessor {
            id: worker_id.into(),
            kind: ActorKind::Worker,
            justification: justification.map(String::from),
            on_behalf_of: Some(on_behalf_of.into()),
        }
    }

    pub fn system(name: &str) -> Accessor {
        Accessor {
            id: name.into(),
            kind: ActorKind::System,
            justification: None,
            on_behalf_of: None,
        }
    }
}

struct TypeInfo {
    schema: Schema,
    sensitive: Vec<String>,
    kms_key_id: Option<String>,
}

pub struct Registry {
    pool: Pool,
    wait: Duration,
    kms: Option<Arc<Kms>>,
    audit: Arc<AuditLog>,
}

const ENC_KEY: &str = "$enc";

/// The most ids one [`Registry::get_many`] takes. A caller splits a longer list.
pub const MAX_READ_MANY: usize = 1000;

/// What a many-read returns: one result for each id asked for, in order.
type ManyRead = Vec<Result<Option<Entity>, DataError>>;

/// Where a write's audit entry goes.
#[derive(Clone, Copy)]
enum WriteAudit {
    /// To the audit database, before the write. The pooled forms, whose write commits on its own.
    Direct,
    /// To `audit_outbox`, in the same transaction as the write. The forms on a caller's transaction.
    Staged,
}

/// The ids of a many-read in canonical form. Refused here, before any statement or audit entry.
fn canonical_ids(ids: &[&str]) -> Result<Vec<String>, DataError> {
    if ids.len() > MAX_READ_MANY {
        return Err(DataError::BadInput("too many entity ids for one read"));
    }
    ids.iter()
        .map(|id| {
            uuid::Uuid::parse_str(id)
                .map(|u| u.to_string())
                .map_err(|_| DataError::BadInput("entity id must be a UUID"))
        })
        .collect()
}

/// A Postgres array literal of canonical UUIDs, which need no quoting.
fn uuid_array<'a>(ids: impl Iterator<Item = &'a str>) -> String {
    format!("{{{}}}", ids.collect::<Vec<_>>().join(","))
}

/// A column that must not be null.
fn column(row: &[Option<String>], i: usize) -> Result<&str, DataError> {
    row.get(i)
        .and_then(Option::as_deref)
        .ok_or(DataError::Corrupt("null column"))
}

fn context(id: &str, prop: &str) -> String {
    format!("{id}/{prop}")
}

impl Registry {
    /// `pool` connects as the app role to the app database. `audit` is required: there is no unaudited registry.
    pub fn new(pool: Pool, audit: Arc<AuditLog>) -> Registry {
        Registry {
            pool,
            wait: Duration::from_secs(5),
            kms: None,
            audit,
        }
    }

    /// Write the audit entry first. If it cannot be written, refuse the access.
    fn audit_first(
        &self,
        who: &Accessor,
        action: &str,
        resource_type: &str,
        resource_id: &str,
        result: AuditResult,
    ) -> Result<(), DataError> {
        self.audit
            .record(&entry(who, action, resource_type, resource_id, result))
            .map_err(DataError::AuditUnavailable)
    }

    /// Audit a write before it is made: directly, or staged on `x`, the write's own transaction.
    fn audit_write<X: Exec + ?Sized>(
        &self,
        x: &mut X,
        mode: WriteAudit,
        who: &Accessor,
        action: &str,
        resource_type: &str,
        resource_id: &str,
    ) -> Result<(), DataError> {
        match mode {
            WriteAudit::Direct => self.audit_first(
                who,
                action,
                resource_type,
                resource_id,
                AuditResult::Allowed,
            ),
            WriteAudit::Staged => self
                .audit
                .stage_on(
                    x,
                    &entry(
                        who,
                        action,
                        resource_type,
                        resource_id,
                        AuditResult::Allowed,
                    ),
                    None,
                )
                .map_err(DataError::AuditUnavailable),
        }
    }

    /// Move committed audit entries staged by writes on callers' transactions to the audit database. Returns how many
    /// moved. Run it after such a transaction commits, or on a timer: a staged entry is durable already, and this
    /// only delivers it (`docs/design/data.md`).
    pub fn drain_audit_outbox(&self) -> Result<usize, DataError> {
        let mut c = self.pool.get(self.wait)?;
        self.audit
            .drain_outbox(&mut c)
            .map_err(DataError::AuditUnavailable)
    }

    /// Enable field encryption. Without it, types with sensitive properties are refused.
    pub fn with_kms(mut self, kms: Arc<Kms>) -> Registry {
        self.kms = Some(kms);
        self
    }

    /// Register an immutable type definition. Changing its schema or encryption policy requires an explicit migration.
    pub fn register_type(
        &self,
        who: &Accessor,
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
        self.audit_first(
            who,
            "entity_type.register",
            "entity_type",
            name,
            AuditResult::Allowed,
        )?;
        let mut c = self.pool.get(self.wait)?;
        c.batch_execute("begin")?;
        let inserted = c.query(
            "insert into entity_types (type, schema, sensitive, kms_key_id)
             values ($1, $2::jsonb, array(select jsonb_array_elements_text($3::jsonb)), $4)
             on conflict (type) do nothing returning type",
            &[
                Some(name),
                Some(&schema_text),
                Some(&sensitive_text),
                kms_key_id,
            ],
        )?;
        if inserted.rows.is_empty() {
            let existing = c.query("select schema::text, to_jsonb(sensitive)::text, kms_key_id from entity_types where type = $1", &[Some(name)])?;
            let row = existing
                .rows
                .first()
                .ok_or(DataError::Corrupt("registered type vanished"))?;
            let stored_schema: Value =
                serde_json::from_str(row[0].as_deref().ok_or(DataError::Corrupt("null schema"))?)
                    .map_err(|_| DataError::Corrupt("schema is not JSON"))?;
            let stored_sensitive: Value = serde_json::from_str(
                row[1]
                    .as_deref()
                    .ok_or(DataError::Corrupt("null sensitive list"))?,
            )
            .map_err(|_| DataError::Corrupt("sensitive list is not JSON"))?;
            let expected_sensitive: Value = serde_json::from_str(&sensitive_text)
                .map_err(|_| DataError::Corrupt("sensitive list is not JSON"))?;
            if stored_schema != *schema
                || stored_sensitive != expected_sensitive
                || row[2].as_deref() != kms_key_id
            {
                return Err(DataError::BadInput(
                    "type definition is already registered; use an explicit migration",
                ));
            }
        }
        c.batch_execute("commit")?;
        Ok(())
    }

    fn load_type(&self, name: &str) -> Result<TypeInfo, DataError> {
        let mut c = self.pool.get(self.wait)?;
        Self::load_type_on(&mut *c, name)
    }

    fn load_type_on<X: Exec + ?Sized>(x: &mut X, name: &str) -> Result<TypeInfo, DataError> {
        let r = x.run("select schema::text, to_jsonb(sensitive)::text, kms_key_id from entity_types where type = $1", &[Some(name)])?;
        let row = r
            .rows
            .first()
            .ok_or_else(|| DataError::UnknownType(name.to_string()))?;
        Self::type_info(row)
    }

    /// Build a type from its `schema`, `sensitive` and `kms_key_id` columns.
    fn type_info(row: &[Option<String>]) -> Result<TypeInfo, DataError> {
        let schema_json: Value =
            serde_json::from_str(row[0].as_deref().ok_or(DataError::Corrupt("null schema"))?)
                .map_err(|_| DataError::Corrupt("schema is not JSON"))?;
        let sensitive: Vec<String> = serde_json::from_str(
            row[1]
                .as_deref()
                .ok_or(DataError::Corrupt("null sensitive list"))?,
        )
        .map_err(|_| DataError::Corrupt("bad sensitive list"))?;
        Ok(TypeInfo {
            schema: Schema::compile(&schema_json).map_err(DataError::BadSchema)?,
            sensitive,
            kms_key_id: row[2].clone(),
        })
    }

    /// The KMS and key id, or an error if this type needs encryption and cannot have it.
    fn crypto<'a>(
        &'a self,
        ty: &'a TypeInfo,
        type_name: &str,
    ) -> Result<Option<(&'a Kms, &'a str)>, DataError> {
        if ty.sensitive.is_empty() {
            return Ok(None);
        }
        match (&self.kms, &ty.kms_key_id) {
            (Some(kms), Some(key)) => Ok(Some((kms.as_ref(), key.as_str()))),
            _ => Err(DataError::EncryptionRequired(type_name.to_string())),
        }
    }

    fn seal(
        kms: &Kms,
        key_id: &str,
        ty: &TypeInfo,
        id: &str,
        props: &Value,
    ) -> Result<Value, DataError> {
        let mut out = props.clone();
        if let Some(map) = out.as_object_mut() {
            for prop in &ty.sensitive {
                if let Some(v) = map.get(prop) {
                    let plain = serde_json::to_vec(v)
                        .map_err(|_| DataError::BadInput("unserializable property"))?;
                    let env = kms.encrypt(key_id, &context(id, prop), &plain)?;
                    map.insert(prop.clone(), json!({ ENC_KEY: env }));
                }
            }
        }
        Ok(out)
    }

    fn open_props(
        kms: &Kms,
        key_id: &str,
        ty: &TypeInfo,
        id: &str,
        stored: Value,
    ) -> Result<Value, DataError> {
        let mut out = stored;
        if let Some(map) = out.as_object_mut() {
            for prop in &ty.sensitive {
                let Some(v) = map.get(prop) else { continue };
                // A sensitive property stored as anything but an envelope means someone wrote around us.
                let env = v
                    .as_object()
                    .filter(|o| o.len() == 1)
                    .and_then(|o| o.get(ENC_KEY))
                    .and_then(Value::as_str)
                    .ok_or(DataError::Corrupt("sensitive property is not encrypted"))?;
                let plain = kms.decrypt(key_id, &context(id, prop), env)?;
                let value = serde_json::from_slice(&plain)
                    .map_err(|_| DataError::Corrupt("decrypted value is not JSON"))?;
                map.insert(prop.clone(), value);
            }
        }
        Ok(out)
    }

    /// Validate `properties` against the type's schema, encrypt sensitive properties, and insert. Returns the new id.
    pub fn create(
        &self,
        who: &Accessor,
        entity_type: &str,
        properties: &Value,
        tenant_id: Option<&str>,
    ) -> Result<String, DataError> {
        let mut c = self.pool.get(self.wait)?;
        self.create_on(
            &mut *c,
            WriteAudit::Direct,
            who,
            entity_type,
            properties,
            tenant_id,
        )
    }

    /// Like `create`, on the caller's open transaction, so the entity commits or rolls back with the caller's own rows.
    /// `tx` must be on the app database as the app role. The audit entry is staged in `tx`: it is durable if and only
    /// if `tx` commits, and it reaches the audit database at the next [`Registry::drain_audit_outbox`].
    pub fn create_in_tx(
        &self,
        tx: &mut Transaction<'_>,
        who: &Accessor,
        entity_type: &str,
        properties: &Value,
        tenant_id: Option<&str>,
    ) -> Result<String, DataError> {
        self.create_on(
            tx,
            WriteAudit::Staged,
            who,
            entity_type,
            properties,
            tenant_id,
        )
    }

    /// The one body of `create` and `create_in_tx`.
    fn create_on<X: Exec + ?Sized>(
        &self,
        x: &mut X,
        mode: WriteAudit,
        who: &Accessor,
        entity_type: &str,
        properties: &Value,
        tenant_id: Option<&str>,
    ) -> Result<String, DataError> {
        let ty = Self::load_type_on(x, entity_type)?;
        let crypto = self.crypto(&ty, entity_type)?;
        let violations = ty.schema.validate(properties);
        if !violations.is_empty() {
            return Err(DataError::Invalid(violations));
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.audit_write(x, mode, who, "create", entity_type, &id)?;
        let stored = match crypto {
            Some((kms, key)) => Self::seal(kms, key, &ty, &id, properties)?,
            None => properties.clone(),
        };
        let text = stored.to_string();
        x.run("insert into entities (id, type, properties, tenant_id) values ($1::uuid, $2, $3::jsonb, $4::uuid)", &[Some(&id), Some(entity_type), Some(&text), tenant_id])?;
        Ok(id)
    }

    /// The type of the entity with this id. With `tenant`, an entity of another tenant is reported as missing, so one
    /// tenant cannot tell that another's id exists.
    fn entity_type_of(&self, id: &str, tenant: Option<&str>) -> Result<String, DataError> {
        let mut c = self.pool.get(self.wait)?;
        Self::entity_type_on(&mut *c, id, tenant)
    }

    fn entity_type_on<X: Exec + ?Sized>(
        x: &mut X,
        id: &str,
        tenant: Option<&str>,
    ) -> Result<String, DataError> {
        let t = x.run(
            "select type from entities where id = $1::uuid and ($2::uuid is null or tenant_id = $2::uuid)",
            &[Some(id), tenant],
        )?;
        t.rows
            .first()
            .and_then(|r| r[0].clone())
            .ok_or(DataError::NotFound)
    }

    /// Replace an entity's properties. `expected_version` makes it an optimistic-lock update:
    /// it returns false if the row changed since it was read.
    pub fn update(
        &self,
        who: &Accessor,
        id: &str,
        properties: &Value,
        expected_version: i64,
    ) -> Result<bool, DataError> {
        self.update_inner(who, id, properties, expected_version, None)
    }

    /// Like `update`, but only for an entity of `tenant`. An entity of another tenant is `NotFound`.
    pub fn update_in_tenant(
        &self,
        who: &Accessor,
        tenant: &str,
        id: &str,
        properties: &Value,
        expected_version: i64,
    ) -> Result<bool, DataError> {
        let tenant = uuid::Uuid::parse_str(tenant)
            .map_err(|_| DataError::BadInput("tenant id must be a UUID"))?
            .to_string();
        self.update_inner(who, id, properties, expected_version, Some(&tenant))
    }

    fn update_inner(
        &self,
        who: &Accessor,
        id: &str,
        properties: &Value,
        expected_version: i64,
        tenant: Option<&str>,
    ) -> Result<bool, DataError> {
        let canonical_id = uuid::Uuid::parse_str(id)
            .map_err(|_| DataError::BadInput("entity id must be a UUID"))?
            .to_string();
        let id = canonical_id.as_str();
        let entity_type = self.entity_type_of(id, tenant)?;
        let ty = self.load_type(&entity_type)?;
        let crypto = self.crypto(&ty, &entity_type)?;
        let violations = ty.schema.validate(properties);
        if !violations.is_empty() {
            return Err(DataError::Invalid(violations));
        }
        self.audit_first(who, "update", &entity_type, id, AuditResult::Allowed)?;
        let stored = match crypto {
            Some((kms, key)) => Self::seal(kms, key, &ty, id, properties)?,
            None => properties.clone(),
        };
        let text = stored.to_string();
        let version = expected_version.to_string();
        let mut c = self.pool.get(self.wait)?;
        let r = c.query("update entities set properties = $2::jsonb, version = version + 1, updated_at = now() where id = $1::uuid and version = $3::int", &[Some(id), Some(&text), Some(&version)])?;
        Ok(r.affected() == Some(1))
    }

    /// Read one entity. The read is audited first: the entry is written before any property is fetched,
    /// and if it cannot be written the read is refused. A lookup for an id that does not exist is audited
    /// too, as denied, so probing for ids leaves a trace.
    pub fn get(&self, who: &Accessor, id: &str) -> Result<Option<Entity>, DataError> {
        self.get_inner(who, id, None)
    }

    /// Like `get`, but only for an entity of `tenant`. An entity of another tenant reads as missing, and the probe
    /// is audited as denied.
    pub fn get_in_tenant(
        &self,
        who: &Accessor,
        tenant: &str,
        id: &str,
    ) -> Result<Option<Entity>, DataError> {
        let tenant = uuid::Uuid::parse_str(tenant)
            .map_err(|_| DataError::BadInput("tenant id must be a UUID"))?
            .to_string();
        self.get_inner(who, id, Some(&tenant))
    }

    fn get_inner(
        &self,
        who: &Accessor,
        id: &str,
        tenant: Option<&str>,
    ) -> Result<Option<Entity>, DataError> {
        let mut c = self.pool.get(self.wait)?;
        self.get_on(&mut *c, who, id, tenant)
    }

    /// Like `get`, on the caller's open transaction, so it sees the caller's uncommitted rows. The read is audited
    /// directly in the audit database before any property is fetched, as `get` is, and that entry stays even if the
    /// caller rolls back: the properties were read either way.
    pub fn get_in_tx(
        &self,
        tx: &mut Transaction<'_>,
        who: &Accessor,
        id: &str,
    ) -> Result<Option<Entity>, DataError> {
        self.get_on(tx, who, id, None)
    }

    /// The one body of `get`, `get_in_tenant`, and `get_in_tx`.
    fn get_on<X: Exec + ?Sized>(
        &self,
        x: &mut X,
        who: &Accessor,
        id: &str,
        tenant: Option<&str>,
    ) -> Result<Option<Entity>, DataError> {
        let entity_type = match Self::entity_type_on(x, id, tenant) {
            Ok(t) => t,
            Err(DataError::NotFound) => {
                self.audit_first(who, "read", "unknown", id, AuditResult::Denied)?;
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        self.audit_first(who, "read", &entity_type, id, AuditResult::Allowed)?;
        let r = x.run("select id::text, type, properties::text, version::text, tenant_id::text from entities where id = $1::uuid", &[Some(id)])?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        let stored = Self::stored_properties(row)?;
        let ty = Self::load_type_on(x, &entity_type)?;
        self.open_entity(row, entity_type, &ty, stored).map(Some)
    }

    fn stored_properties(row: &[Option<String>]) -> Result<Value, DataError> {
        serde_json::from_str(column(row, 2)?)
            .map_err(|_| DataError::Corrupt("properties are not JSON"))
    }

    /// The entity in a fetched row of `id, type, properties, version, tenant_id`, its sensitive properties opened.
    fn open_entity(
        &self,
        row: &[Option<String>],
        entity_type: String,
        ty: &TypeInfo,
        stored: Value,
    ) -> Result<Entity, DataError> {
        let id = column(row, 0)?;
        let properties = match self.crypto(ty, &entity_type)? {
            Some((kms, key)) => Self::open_props(kms, key, ty, id, stored)?,
            None => stored,
        };
        Ok(Entity {
            id: id.to_string(),
            entity_type,
            properties,
            version: column(row, 3)?
                .parse()
                .map_err(|_| DataError::Corrupt("bad version"))?,
            tenant_id: row[4].clone(),
        })
    }

    /// Read many entities, as [`Registry::get`] reads one: one result for each id, in the order asked. The app
    /// database sees at most three statements. The audit entries, one for each id and each in its own transaction, go
    /// to the audit database in one round trip and have all committed before any property is fetched.
    ///
    /// The outer error returns no property. An id that is not a UUID, or more than [`MAX_READ_MANY`] ids, is
    /// [`DataError::BadInput`] with nothing read or audited. An inner error is the failure of that one entity.
    pub fn get_many(&self, who: &Accessor, ids: &[&str]) -> Result<ManyRead, DataError> {
        // Refused input and an empty list take no connection.
        if canonical_ids(ids)?.is_empty() {
            return Ok(Vec::new());
        }
        let mut c = self.pool.get(self.wait)?;
        self.get_many_on(&mut *c, who, ids)
    }

    /// Like `get_many`, on the caller's open transaction, so it sees the caller's uncommitted rows. The audit entries
    /// go straight to the audit database and stay even if the caller rolls back, as for [`Registry::get_in_tx`].
    pub fn get_many_in_tx(
        &self,
        tx: &mut Transaction<'_>,
        who: &Accessor,
        ids: &[&str],
    ) -> Result<ManyRead, DataError> {
        self.get_many_on(tx, who, ids)
    }

    /// The one body of `get_many` and `get_many_in_tx`.
    fn get_many_on<X: Exec + ?Sized>(
        &self,
        x: &mut X,
        who: &Accessor,
        ids: &[&str],
    ) -> Result<ManyRead, DataError> {
        let ids = canonical_ids(ids)?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let asked: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
        let found = x.run(
            "select id::text, type from entities where id = any($1::uuid[])",
            &[Some(&uuid_array(asked.into_iter()))],
        )?;
        let mut types_of = BTreeMap::new();
        for row in &found.rows {
            types_of.insert(column(row, 0)?, column(row, 1)?);
        }

        let entries: Vec<AuditEntry> = ids
            .iter()
            .map(|id| match types_of.get(id.as_str()) {
                Some(entity_type) => entry(who, "read", entity_type, id, AuditResult::Allowed),
                None => entry(who, "read", "unknown", id, AuditResult::Denied),
            })
            .collect();
        self.audit
            .record_many(&entries)
            .map_err(DataError::AuditUnavailable)?;
        if types_of.is_empty() {
            return Ok(ids.iter().map(|_| Ok(None)).collect());
        }

        // Only the ids whose entries say `allowed`: one that appeared since the lookup was audited as denied.
        let fetched = x.run(
            "select id::text, type, properties::text, version::text, tenant_id::text from entities where id = any($1::uuid[])",
            &[Some(&uuid_array(types_of.keys().copied()))],
        )?;
        let mut rows = BTreeMap::new();
        for row in &fetched.rows {
            rows.insert(column(row, 0)?, row);
        }

        let names: BTreeSet<&str> = types_of.values().copied().collect();
        let definitions = x.run(
            "select schema::text, to_jsonb(sensitive)::text, kms_key_id, type from entity_types where type in (select jsonb_array_elements_text($1::jsonb))",
            &[Some(&json!(names).to_string())],
        )?;
        // Each schema is compiled once. One that does not load keeps its row, to give each position its own error.
        let mut types = BTreeMap::new();
        for row in &definitions.rows {
            types.insert(column(row, 3)?, (row, Self::type_info(row)));
        }

        Ok(ids
            .iter()
            .map(|id| {
                let Some(row) = rows.get(id.as_str()) else {
                    return Ok(None);
                };
                // The type the audit entry names.
                let entity_type = types_of[id.as_str()];
                let stored = Self::stored_properties(row)?;
                let loaded;
                let ty = match types.get(entity_type) {
                    Some((_, Ok(ty))) => ty,
                    Some((definition, Err(_))) => {
                        loaded = Self::type_info(definition)?;
                        &loaded
                    }
                    None => return Err(DataError::UnknownType(entity_type.to_string())),
                };
                self.open_entity(row, entity_type.to_string(), ty, stored)
                    .map(Some)
            })
            .collect())
    }

    /// Re-encrypt every entity of `entity_type` whose sensitive properties use an older key version, and every stored
    /// content chunk of those entities that does. Returns how many entities were rewritten, plus how many chunked
    /// contents were. Old versions stay readable throughout, so this is safe
    /// to run under load (DATA-C-016, DATA-C-024). An entity that changed while it was being rewritten is
    /// skipped and picked up on the next run.
    pub fn reencrypt_stale(&self, who: &Accessor, entity_type: &str) -> Result<usize, DataError> {
        let ty = self.load_type(entity_type)?;
        let Some((kms, key)) = self.crypto(&ty, entity_type)? else {
            return Ok(0);
        };
        self.audit_first(who, "reencrypt", entity_type, "*", AuditResult::Allowed)?;
        let current = kms.current_version();
        let mut rewritten = 0;
        let mut after = String::from("00000000-0000-0000-0000-000000000000");
        loop {
            let page = {
                let mut c = self.pool.get(self.wait)?;
                c.query("select id::text, properties::text, version::text from entities where type = $1 and id > $2::uuid order by id limit 200", &[Some(entity_type), Some(&after)])?
            };
            let Some(last) = page.rows.last() else { break };
            after = last[0].clone().ok_or(DataError::Corrupt("null id"))?;
            for row in &page.rows {
                let col = |i: usize| row[i].as_deref().ok_or(DataError::Corrupt("null column"));
                let (id, version) = (col(0)?, col(2)?);
                let stored: Value = serde_json::from_str(col(1)?)
                    .map_err(|_| DataError::Corrupt("properties are not JSON"))?;
                let stale = ty.sensitive.iter().filter_map(|p| stored.get(p)).any(|v| {
                    v.get(ENC_KEY)
                        .and_then(Value::as_str)
                        .and_then(|e| Kms::version_of(e).ok())
                        .is_some_and(|ver| ver < current)
                });
                if !stale {
                    continue;
                }
                let plain = Self::open_props(kms, key, &ty, id, stored)?;
                let sealed = Self::seal(kms, key, &ty, id, &plain)?.to_string();
                let mut c = self.pool.get(self.wait)?;
                let r = c.query("update entities set properties = $2::jsonb, version = version + 1, updated_at = now() where id = $1::uuid and version = $3::int", &[Some(id), Some(&sealed), Some(version)])?;
                if r.affected() == Some(1) {
                    rewritten += 1;
                }
            }
        }
        Ok(rewritten + self.reencrypt_stale_content(kms, key, entity_type)?)
    }
}

/// The audit entry for `who` doing `action` to one resource.
fn entry(
    who: &Accessor,
    action: &str,
    resource_type: &str,
    resource_id: &str,
    result: AuditResult,
) -> AuditEntry {
    AuditEntry {
        action: action.into(),
        actor_id: who.id.clone(),
        actor_kind: who.kind,
        resource_type: resource_type.into(),
        resource_id: resource_id.into(),
        result,
        justification: who.justification.clone(),
        on_behalf_of: who.on_behalf_of.clone(),
    }
}

#[cfg(test)]
mod many_read_tests;

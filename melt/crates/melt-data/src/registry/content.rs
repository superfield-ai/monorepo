//! Large content of an entity, stored and read as a stream of bounded encrypted chunks (`docs/design/data.md`, "Large
//! content in chunks").
//!
//! [`Registry::create_with_content`] reads the caller's stream one chunk at a time and commits the entity, the content's
//! manifest row, and every chunk in one transaction. [`Registry::open_content`] audits the read, then returns a
//! [`ContentReader`] that fetches, authenticates, and yields one chunk per call. It also reads a value stored whole, as
//! a string property of the entity, so a caller has one read path for both.
//!
//! The manifest row is not trusted. Every chunk's authenticated context names the entity, the content, the property
//! name, the total size, the chunk's index, and the chunk count (`melt_cred::chunk`), so a row that was swapped,
//! reordered, moved, or cut off fails the read before any byte past it is yielded.

use super::{context, Accessor, DataError, Registry, TypeInfo, WriteAudit};
use melt_core::AuditResult;
use melt_cred::chunk::{chunk_count, chunk_len, CHUNK_LEN, MAX_CHUNK_ENVELOPE_LEN};
use melt_cred::kms::{Kms, KmsError};
use melt_cred::Zeroizing;
use serde_json::{json, Value};
use std::fmt;
use std::io::{self, Read};

/// New content to store with a new entity.
pub struct NewContent<'a> {
    /// The content's name. It must be one of the type's sensitive properties, and absent from the entity's properties.
    pub name: &'a str,
    /// The exact number of bytes `source` yields. It is part of what every chunk authenticates.
    pub size: u64,
    pub source: &'a mut dyn Read,
}

/// Why a chunk was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum ChunkFault {
    /// There is no row for this chunk.
    Missing,
    /// The stored chunk is not the one sealed for this place: it was changed, cut short, or moved here from another
    /// index or content. Or the key version it names is not held.
    Rejected(KmsError),
}

impl fmt::Display for ChunkFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChunkFault::Missing => f.write_str("is missing"),
            ChunkFault::Rejected(e) => write!(f, "was refused: {e}"),
        }
    }
}

/// One read of one entity's content. Each [`ContentReader::next_chunk`] yields the next bytes, so the reader holds one
/// chunk at a time and no database connection between calls.
pub struct ContentReader<'r> {
    registry: &'r Registry,
    size: u64,
    stored: Stored,
}

enum Stored {
    /// A string property, read and opened whole when the reader was made.
    Whole {
        bytes: Zeroizing<Vec<u8>>,
        at: usize,
    },
    Chunked {
        key_id: String,
        content_id: String,
        /// What every chunk's context names: [`chunk_context`].
        context: String,
        next: u64,
    },
}

impl fmt::Debug for ContentReader<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContentReader")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl ContentReader<'_> {
    /// The whole content's length in bytes, as the store records it. For chunked content it is proven by the first
    /// chunk that opens.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The next bytes, at most [`CHUNK_LEN`] of them, or `None` after the last. Content is complete only once this
    /// returns `Ok(None)`. A chunk that is missing or does not authenticate is [`DataError::Chunk`]. The reader does
    /// not move past a failure, so a later call tries the same chunk again.
    pub fn next_chunk(&mut self) -> Result<Option<Zeroizing<Vec<u8>>>, DataError> {
        match &mut self.stored {
            Stored::Whole { bytes, at } => {
                if *at >= bytes.len() {
                    return Ok(None);
                }
                let end = bytes.len().min(*at + CHUNK_LEN);
                let piece = Zeroizing::new(bytes[*at..end].to_vec());
                *at = end;
                Ok(Some(piece))
            }
            Stored::Chunked {
                key_id,
                content_id,
                context,
                next,
            } => {
                let index = *next;
                if chunk_len(self.size, index).is_none() {
                    return Ok(None);
                }
                let refused = |fault| DataError::Chunk {
                    content_id: content_id.clone(),
                    index,
                    count: chunk_count(self.size),
                    fault,
                };
                let kms = self
                    .registry
                    .kms
                    .as_deref()
                    .ok_or(DataError::Corrupt("chunked content with no key service"))?;
                // The length bound is applied by the database, so an oversized row is never fetched.
                let (at, bound) = (index.to_string(), MAX_CHUNK_ENVELOPE_LEN.to_string());
                let r = {
                    let mut c = self.registry.pool.get(self.registry.wait)?;
                    c.query(
                        "select case when octet_length(envelope) <= $3::int then envelope end
                         from entity_content_chunks where content_id = $1::uuid and idx = $2::int",
                        &[Some(content_id), Some(&at), Some(&bound)],
                    )?
                };
                let row = r.rows.first().ok_or_else(|| refused(ChunkFault::Missing))?;
                let envelope = row[0]
                    .as_deref()
                    .ok_or_else(|| refused(ChunkFault::Rejected(KmsError::BadEnvelope)))?;
                let plain = kms
                    .decrypt_chunk(key_id, context, self.size, index, envelope)
                    .map_err(|e| refused(ChunkFault::Rejected(e)))?;
                *next += 1;
                // Empty content is one empty chunk. It authenticates the length and yields nothing.
                Ok((!plain.is_empty()).then_some(plain))
            }
        }
    }
}

/// The name of one stored content in its chunks' contexts. Both ids are canonical UUIDs of fixed width and the property
/// name comes last, so no two contents share it.
fn chunk_context(entity_id: &str, content_id: &str, name: &str) -> String {
    format!("{content_id}/{}", context(entity_id, name))
}

/// Fill `buf` from `source`, stopping early only at the end of the stream. Returns how many bytes were read.
fn fill(source: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match source.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(got) => n += got,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

impl Registry {
    /// Create an entity together with one large content, read from `content.source` one chunk at a time. Nothing is
    /// stored unless every chunk is: the entity, the manifest, and the chunks commit in one transaction, and a source
    /// that fails or does not hold exactly `content.size` bytes rolls it all back. `properties` is validated as
    /// [`Registry::create`] validates it, and does not hold the content. The write is audited as `create` before
    /// anything is stored. The call holds one pool connection and its transaction while it reads the source.
    pub fn create_with_content(
        &self,
        who: &Accessor,
        entity_type: &str,
        properties: &Value,
        tenant_id: Option<&str>,
        content: NewContent<'_>,
    ) -> Result<String, DataError> {
        let NewContent { name, size, source } = content;
        let count = chunk_count(size);
        if i32::try_from(count).is_err() {
            return Err(DataError::BadInput("content is too large to store"));
        }
        let mut c = self.pool.get(self.wait)?;
        c.transaction(|tx| {
            let ty = Self::load_type_on(tx, entity_type)?;
            if !ty.sensitive.iter().any(|p| p == name) {
                return Err(DataError::BadInput(
                    "content name must be one of the type's sensitive properties",
                ));
            }
            let (kms, key) = self
                .crypto(&ty, entity_type)?
                .ok_or(DataError::Corrupt("sensitive type with no key"))?;
            if properties.get(name).is_some() {
                return Err(DataError::BadInput(
                    "content is given both whole, as a property, and as a stream",
                ));
            }
            let violations = ty.schema.validate(properties);
            if !violations.is_empty() {
                return Err(DataError::Invalid(violations));
            }
            let id = uuid::Uuid::new_v4().to_string();
            self.audit_write(tx, WriteAudit::Direct, who, "create", entity_type, &id)?;
            let text = Self::seal(kms, key, &ty, &id, properties)?.to_string();
            tx.query("insert into entities (id, type, properties, tenant_id) values ($1::uuid, $2, $3::jsonb, $4::uuid)", &[Some(&id), Some(entity_type), Some(&text), tenant_id])?;

            let content_id = uuid::Uuid::new_v4().to_string();
            tx.query(
                "insert into entity_content (content_id, entity_id, name, size, chunks) values ($1::uuid, $2::uuid, $3, $4::bigint, $5::int)",
                &[Some(&content_id), Some(&id), Some(name), Some(&size.to_string()), Some(&count.to_string())],
            )?;
            let sealed_as = chunk_context(&id, &content_id, name);
            let mut buf = Zeroizing::new(vec![0u8; CHUNK_LEN]);
            for index in 0..count {
                let want = chunk_len(size, index).ok_or(DataError::Corrupt("chunk past the end"))?;
                if fill(source, &mut buf[..want]).map_err(DataError::Source)? != want {
                    return Err(DataError::BadInput(
                        "content stream ended before its declared size",
                    ));
                }
                let envelope = kms.encrypt_chunk(key, &sealed_as, size, index, &buf[..want])?;
                tx.query(
                    "insert into entity_content_chunks (content_id, idx, envelope) values ($1::uuid, $2::int, $3)",
                    &[Some(&content_id), Some(&index.to_string()), Some(&envelope)],
                )?;
            }
            if fill(source, &mut buf[..1]).map_err(DataError::Source)? != 0 {
                return Err(DataError::BadInput(
                    "content stream is longer than its declared size",
                ));
            }
            Ok(id)
        })
    }

    /// Open the content `name` of one entity as a stream. The read is audited first, as [`Registry::get`] is: the entry
    /// is written before anything of the content is fetched, so before the first byte, and if it cannot be written the
    /// read is refused. `None` means there is no such entity, which is audited as denied, or that it holds no content of
    /// this name. Content is either chunked ([`Registry::create_with_content`]) or a string property stored whole,
    /// which is yielded as its UTF-8 bytes.
    pub fn open_content(
        &self,
        who: &Accessor,
        id: &str,
        name: &str,
    ) -> Result<Option<ContentReader<'_>>, DataError> {
        self.open_content_inner(who, id, name, None)
    }

    /// Like `open_content`, but only for an entity of `tenant`. An entity of another tenant reads as missing, and the
    /// probe is audited as denied.
    pub fn open_content_in_tenant(
        &self,
        who: &Accessor,
        tenant: &str,
        id: &str,
        name: &str,
    ) -> Result<Option<ContentReader<'_>>, DataError> {
        let tenant = uuid::Uuid::parse_str(tenant)
            .map_err(|_| DataError::BadInput("tenant id must be a UUID"))?
            .to_string();
        self.open_content_inner(who, id, name, Some(&tenant))
    }

    fn open_content_inner(
        &self,
        who: &Accessor,
        id: &str,
        name: &str,
        tenant: Option<&str>,
    ) -> Result<Option<ContentReader<'_>>, DataError> {
        let mut c = self.pool.get(self.wait)?;
        let entity_type = match Self::entity_type_on(&mut *c, id, tenant) {
            Ok(t) => t,
            Err(DataError::NotFound) => {
                self.audit_first(who, "read", "unknown", id, AuditResult::Denied)?;
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        self.audit_first(who, "read", &entity_type, id, AuditResult::Allowed)?;
        // One statement, so the manifest and the property are read from one snapshot. The property is fetched only
        // when there is no manifest.
        let r = c.query(
            "select e.id::text, m.content_id::text, m.size::text, m.chunks::text, (e.properties -> $2) is not null,
                    case when m.content_id is null then (e.properties -> $2)::text end
             from entities e left join entity_content m on m.entity_id = e.id and m.name = $2
             where e.id = $1::uuid",
            &[Some(id), Some(name)],
        )?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        let entity_id = row[0].as_deref().ok_or(DataError::Corrupt("null id"))?;
        let ty = Self::load_type_on(&mut *c, &entity_type)?;
        let Some(content_id) = row[1].as_deref() else {
            let Some(text) = row[5].as_deref() else {
                return Ok(None);
            };
            let bytes = self.open_whole(&ty, &entity_type, entity_id, name, text)?;
            return Ok(Some(ContentReader {
                registry: self,
                size: bytes.len() as u64,
                stored: Stored::Whole { bytes, at: 0 },
            }));
        };
        if row[4].as_deref() != Some("f") {
            return Err(DataError::Corrupt(
                "content is stored both whole and in chunks",
            ));
        }
        let number = |i: usize| {
            row[i]
                .as_deref()
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or(DataError::Corrupt("bad content manifest"))
        };
        let (size, chunks) = (number(2)?, number(3)?);
        if chunks != chunk_count(size) {
            return Err(DataError::Corrupt(
                "content manifest does not match its size",
            ));
        }
        let (_, key) = self
            .crypto(&ty, &entity_type)?
            .ok_or(DataError::Corrupt("chunked content on a type with no key"))?;
        Ok(Some(ContentReader {
            registry: self,
            size,
            stored: Stored::Chunked {
                key_id: key.to_string(),
                content_id: content_id.to_string(),
                context: chunk_context(entity_id, content_id, name),
                next: 0,
            },
        }))
    }

    /// The bytes of a string property stored whole. `text` is the stored JSON value.
    fn open_whole(
        &self,
        ty: &TypeInfo,
        entity_type: &str,
        id: &str,
        name: &str,
        text: &str,
    ) -> Result<Zeroizing<Vec<u8>>, DataError> {
        let value: Value = serde_json::from_str(text)
            .map_err(|_| DataError::Corrupt("properties are not JSON"))?;
        let mut props = json!({ name: value });
        if let Some((kms, key)) = self.crypto(ty, entity_type)? {
            props = Self::open_props(kms, key, ty, id, props)?;
        }
        match props.get_mut(name).map(Value::take) {
            Some(Value::String(s)) => Ok(Zeroizing::new(s.into_bytes())),
            _ => Err(DataError::BadInput("content property is not a string")),
        }
    }

    /// Re-encrypt every stored chunk of `entity_type` that uses an older key version, a few at a time. Returns how many
    /// contents had a chunk rewritten. A chunk keeps its context, so a read that runs at the same time opens it either
    /// way.
    pub(super) fn reencrypt_stale_content(
        &self,
        kms: &Kms,
        key_id: &str,
        entity_type: &str,
    ) -> Result<usize, DataError> {
        let current = kms.current_version().to_string();
        let mut after = (
            String::from("00000000-0000-0000-0000-000000000000"),
            String::from("-1"),
        );
        let mut rewritten = std::collections::HashSet::new();
        loop {
            // The key version is the first four bytes of the envelope, so its first eight characters hold it. A row
            // that does not start as an envelope counts as stale: opening it fails by name, for its own type only. It
            // is never handed to `decode`, whose error would stop every type's rotation.
            let page = {
                let mut c = self.pool.get(self.wait)?;
                c.query(
                    "select k.content_id::text, k.idx::text, m.entity_id::text, m.name, m.size::text, k.envelope
                     from entity_content_chunks k
                     join entity_content m on m.content_id = k.content_id
                     join entities e on e.id = m.entity_id
                     where e.type = $1 and (k.content_id, k.idx) > ($3::uuid, $4::int)
                       and case when k.envelope ~ '^[A-Za-z0-9_-]{8}'
                           then ('x' || encode(substring(decode(translate(left(k.envelope, 8), '-_', '+/'), 'base64') from 1 for 4), 'hex'))::bit(32)::bigint < $2::bigint
                           else true end
                     order by k.content_id, k.idx limit 4",
                    &[Some(entity_type), Some(&current), Some(&after.0), Some(&after.1)],
                )?
            };
            if page.rows.is_empty() {
                return Ok(rewritten.len());
            }
            for row in &page.rows {
                let col = |i: usize| row[i].as_deref().ok_or(DataError::Corrupt("null column"));
                let (content_id, idx) = (col(0)?, col(1)?);
                let bad = || DataError::Corrupt("bad content manifest");
                let index: u64 = idx.parse().map_err(|_| bad())?;
                let size: u64 = col(4)?.parse().map_err(|_| bad())?;
                let sealed_as = chunk_context(col(2)?, content_id, col(3)?);
                let plain = kms
                    .decrypt_chunk(key_id, &sealed_as, size, index, col(5)?)
                    .map_err(|e| DataError::Chunk {
                        content_id: content_id.to_string(),
                        index,
                        count: chunk_count(size),
                        fault: ChunkFault::Rejected(e),
                    })?;
                let envelope = kms.encrypt_chunk(key_id, &sealed_as, size, index, &plain)?;
                let mut c = self.pool.get(self.wait)?;
                let r = c.query(
                    "update entity_content_chunks set envelope = $3 where content_id = $1::uuid and idx = $2::int",
                    &[Some(content_id), Some(idx), Some(&envelope)],
                )?;
                if r.affected() == Some(1) {
                    rewritten.insert(content_id.to_string());
                }
                after = (content_id.to_string(), idx.to_string());
            }
        }
    }
}

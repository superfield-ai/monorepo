//! Large content in encrypted chunks, against real Postgres: what a damaged store yields, the audit order, content
//! stored whole, and a write that does not finish (`docs/design/data.md`, "Large content in chunks").

mod content_support;

use content_support::{byte_at, who, Env, Pattern};
use melt_cred::chunk::CHUNK_LEN;
use melt_cred::kms::{Kms, KmsError};
use melt_data::registry::content::{ChunkFault, ContentReader, NewContent};
use melt_data::registry::{Accessor, DataError};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::Arc;

/// Four chunks, the last one short.
const SIZE: u64 = 3 * CHUNK_LEN as u64 + 77;

fn pattern(size: u64) -> Pattern {
    Pattern { at: 0, size }
}

fn bytes(size: u64) -> Vec<u8> {
    (0..size).map(byte_at).collect()
}

fn open<'a>(env: &'a Env, id: &str, name: &str) -> ContentReader<'a> {
    env.reg.open_content(&who(), id, name).unwrap().unwrap()
}

/// Every byte the reader yields, and how it ended.
fn drain(reader: &mut ContentReader<'_>) -> (Vec<u8>, Result<(), DataError>) {
    let mut got = Vec::new();
    loop {
        match reader.next_chunk() {
            Ok(Some(chunk)) => {
                assert!(!chunk.is_empty() && chunk.len() <= CHUNK_LEN);
                got.extend_from_slice(&chunk);
            }
            Ok(None) => return (got, Ok(())),
            Err(e) => return (got, Err(e)),
        }
    }
}

#[test]
fn content_round_trips_and_is_stored_as_ciphertext_chunks() {
    let env = Env::new();
    for size in [0, 1, CHUNK_LEN as u64, CHUNK_LEN as u64 + 1, SIZE] {
        let id = env.store(size, &mut pattern(size)).unwrap();
        let mut reader = open(&env, &id, "body");
        assert_eq!(reader.size(), size);
        let (got, end) = drain(&mut reader);
        end.unwrap();
        assert!(got == bytes(size), "size {size}");
        assert!(reader.next_chunk().unwrap().is_none(), "stays at the end");
        // The entity itself reads as any other, without the content.
        let entity = env.reg.get(&who(), &id).unwrap().unwrap();
        assert_eq!(entity.properties, json!({"title": "report"}));
    }
    // Nothing of the plaintext is at rest. A long run of one letter would survive base64 of the plaintext too.
    let text = vec![b'S'; 4096];
    let id = env.store(4096, &mut &text[..]).unwrap();
    let rows = env
        .app_admin()
        .query(
            "select k.envelope from entity_content_chunks k join entity_content m using (content_id) where m.entity_id = $1::uuid",
            &[Some(&id)],
        )
        .unwrap();
    let envelope = rows.rows[0][0].clone().unwrap();
    assert!(!envelope.contains("SSSSSSSS") && !envelope.contains("U1NTU1NT"));
    // Deleting the entity takes its content with it.
    let before = env.count("select count(*)::text from entity_content_chunks");
    env.tamper("delete from entities where id = $1::uuid", &[Some(&id)]);
    assert_eq!(
        env.count("select count(*)::text from entity_content_chunks"),
        before - 1
    );
}

/// The id of the content `body` of an entity.
fn content_of(env: &Env, id: &str) -> String {
    env.app_admin()
        .query(
            "select content_id::text from entity_content where entity_id = $1::uuid and name = 'body'",
            &[Some(id)],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap()
}

/// Reading `id` yields exactly the chunks before `index`, then fails by name on that chunk, and goes on failing.
fn fails_at(env: &Env, id: &str, index: u64, expected: &ChunkFault, case: &str) {
    let content = content_of(env, id);
    let mut reader = open(env, id, "body");
    let (got, end) = drain(&mut reader);
    assert!(
        got == bytes(index * CHUNK_LEN as u64),
        "{case}: yielded {} bytes, not the {index} chunks before the bad one",
        got.len()
    );
    let named = |e: DataError| {
        let text = e.to_string();
        match e {
            DataError::Chunk {
                content_id,
                index: at,
                count,
                fault,
            } => {
                assert_eq!(
                    (content_id.as_str(), at, count),
                    (content.as_str(), index, 4),
                    "{case}"
                );
                assert_eq!(&fault, expected, "{case}");
                assert!(
                    text.contains(&content) && text.contains(&format!("chunk at index {index}")),
                    "{case}: {text}"
                );
            }
            other => panic!("{case}: {other:?}"),
        }
    };
    named(end.expect_err(case));
    named(
        reader
            .next_chunk()
            .expect_err("the reader does not move on"),
    );
}

const SWAP: &str = "update entity_content_chunks k set envelope = o.envelope from entity_content_chunks o
     where k.content_id = $1::uuid and o.content_id = $1::uuid and (k.idx, o.idx) in (($2::int, $3::int), ($3::int, $2::int))";

#[test]
fn a_swapped_reordered_or_truncated_chunk_fails_by_name_before_any_byte_past_it() {
    let env = Env::new();
    let rejected = ChunkFault::Rejected(KmsError::DecryptFailed);
    let fresh = || {
        let id = env.store(SIZE, &mut pattern(SIZE)).unwrap();
        let content = content_of(&env, &id);
        (id, content)
    };

    // Two chunks swapped.
    let (id, content) = fresh();
    env.tamper(SWAP, &[Some(&content), Some("1"), Some("2")]);
    fails_at(&env, &id, 1, &rejected, "swapped");

    // The first two swapped: not one byte is yielded.
    let (id, content) = fresh();
    env.tamper(SWAP, &[Some(&content), Some("0"), Some("1")]);
    fails_at(&env, &id, 0, &rejected, "swapped at the start");

    // Reordered: the rows renumbered, so chunks 1, 2, and 3 sit one place round.
    let (id, content) = fresh();
    env.tamper(
        "update entity_content_chunks set idx = idx + 100 where content_id = $1::uuid and idx > 0",
        &[Some(&content)],
    );
    env.tamper(
        "update entity_content_chunks set idx = case idx when 101 then 3 when 102 then 1 else 2 end
         where content_id = $1::uuid and idx > 100",
        &[Some(&content)],
    );
    fails_at(&env, &id, 1, &rejected, "reordered");

    // The same index of another content, of the same length.
    let (id, content) = fresh();
    let (_, other) = fresh();
    env.tamper(
        "update entity_content_chunks set envelope = (select envelope from entity_content_chunks where content_id = $2::uuid and idx = 2)
         where content_id = $1::uuid and idx = 2",
        &[Some(&content), Some(&other)],
    );
    fails_at(&env, &id, 2, &rejected, "from another content");

    // The last chunk gone.
    let (id, content) = fresh();
    env.tamper(
        "delete from entity_content_chunks where content_id = $1::uuid and idx = 3",
        &[Some(&content)],
    );
    fails_at(&env, &id, 3, &ChunkFault::Missing, "truncated");

    // A chunk in the middle gone: the later ones do not close the gap.
    let (id, content) = fresh();
    env.tamper(
        "delete from entity_content_chunks where content_id = $1::uuid and idx = 1",
        &[Some(&content)],
    );
    fails_at(&env, &id, 1, &ChunkFault::Missing, "a hole");

    // A chunk cut short.
    let (id, content) = fresh();
    env.tamper(
        "update entity_content_chunks set envelope = left(envelope, length(envelope) - 400) where content_id = $1::uuid and idx = 2",
        &[Some(&content)],
    );
    fails_at(&env, &id, 2, &rejected, "a cut chunk");

    // A row too long to be any chunk is refused without being fetched.
    let (id, content) = fresh();
    env.tamper(
        "update entity_content_chunks set envelope = repeat('A', 3000000) where content_id = $1::uuid and idx = 1",
        &[Some(&content)],
    );
    fails_at(
        &env,
        &id,
        1,
        &ChunkFault::Rejected(KmsError::BadEnvelope),
        "oversized",
    );
}

#[test]
fn a_changed_manifest_fails_before_the_first_byte() {
    let env = Env::new();
    let fresh = || {
        let id = env.store(SIZE, &mut pattern(SIZE)).unwrap();
        let content = content_of(&env, &id);
        (id, content)
    };
    let first_read = |id: &str| {
        let (got, end) = drain(&mut open(&env, id, "body"));
        assert!(got.is_empty(), "yielded {} bytes", got.len());
        end.unwrap_err()
    };
    let refused_at_0 = |e: DataError| {
        assert!(
            matches!(
                e,
                DataError::Chunk {
                    index: 0,
                    fault: ChunkFault::Rejected(KmsError::DecryptFailed),
                    ..
                }
            ),
            "{e:?}"
        )
    };
    let size = |n: u64| n.to_string();

    // The tail cut off and the manifest rewritten to match.
    let (id, content) = fresh();
    env.tamper(
        "delete from entity_content_chunks where content_id = $1::uuid and idx = 3",
        &[Some(&content)],
    );
    env.tamper(
        "update entity_content set chunks = 3, size = $2::bigint where content_id = $1::uuid",
        &[Some(&content), Some(&size(3 * CHUNK_LEN as u64))],
    );
    refused_at_0(first_read(&id));

    // The size shortened inside the last chunk.
    let (id, content) = fresh();
    env.tamper(
        "update entity_content set size = size - 1 where content_id = $1::uuid",
        &[Some(&content)],
    );
    refused_at_0(first_read(&id));

    // A count that does not fit the size is refused at the open.
    let (id, content) = fresh();
    env.tamper(
        "update entity_content set chunks = 3 where content_id = $1::uuid",
        &[Some(&content)],
    );
    let e = env.reg.open_content(&who(), &id, "body").unwrap_err();
    assert!(
        matches!(e, DataError::Corrupt(m) if m.contains("manifest")),
        "{e:?}"
    );

    // The whole content moved to another entity.
    let (id, content) = fresh();
    let (victim, own) = fresh();
    env.tamper(
        "delete from entity_content where content_id = $1::uuid",
        &[Some(&own)],
    );
    env.tamper(
        "update entity_content set entity_id = $2::uuid where content_id = $1::uuid",
        &[Some(&content), Some(&victim)],
    );
    refused_at_0(first_read(&victim));
    assert!(env.reg.open_content(&who(), &id, "body").unwrap().is_none());

    // The content renamed to another sensitive property of the same entity.
    let (id, content) = fresh();
    env.tamper(
        "update entity_content set name = 'scan' where content_id = $1::uuid",
        &[Some(&content)],
    );
    let (got, end) = drain(&mut open(&env, &id, "scan"));
    assert!(got.is_empty());
    refused_at_0(end.unwrap_err());
}

#[test]
fn the_read_is_audited_before_the_first_byte_and_refused_if_it_cannot_be() {
    let env = Env::new();
    let id = env.store(SIZE, &mut pattern(SIZE)).unwrap();
    let entry = |action: &str, result: &str| {
        (
            action.to_string(),
            "document".to_string(),
            result.to_string(),
        )
    };
    assert_eq!(env.audit_of(&id), [entry("create", "allowed")]);

    // The entry is there once the stream is open, before a chunk was asked for.
    let mut reader = open(&env, &id, "body");
    assert_eq!(
        env.audit_of(&id),
        [entry("create", "allowed"), entry("read", "allowed")]
    );
    // One read, one entry, however many chunks.
    drain(&mut reader).1.unwrap();
    assert_eq!(env.audit_of(&id).len(), 2);

    // Another tenant, and an id that does not exist, read as missing and are audited as denied.
    let tenant = "11111111-1111-4111-8111-111111111111";
    assert!(env
        .reg
        .open_content_in_tenant(&who(), tenant, &id, "body")
        .unwrap()
        .is_none());
    assert_eq!(env.audit_of(&id)[2].2, "denied");
    let nobody = "22222222-2222-4222-8222-222222222222";
    assert!(env
        .reg
        .open_content(&who(), nobody, "body")
        .unwrap()
        .is_none());
    assert_eq!(
        env.audit_of(nobody),
        [("read".into(), "unknown".into(), "denied".into())]
    );

    // With no way to audit, there is no stream. The manifest is damaged too: had the content been looked at first,
    // the error would name the manifest.
    env.tamper(
        "update entity_content set chunks = 3 where entity_id = $1::uuid",
        &[Some(&id)],
    );
    env.break_audit();
    let e = env.reg.open_content(&who(), &id, "body").unwrap_err();
    assert!(matches!(e, DataError::AuditUnavailable(_)), "{e:?}");
    // The write is refused the same way, and stores nothing.
    let entities = env.count("select count(*)::text from entities");
    let mut untouched = pattern(SIZE);
    let e = env.store(SIZE, &mut untouched).unwrap_err();
    assert!(matches!(e, DataError::AuditUnavailable(_)), "{e:?}");
    assert_eq!(untouched.at, 0, "the source was not read");
    assert_eq!(env.count("select count(*)::text from entities"), entities);
}

#[test]
fn a_tenants_content_opens_for_that_tenant() {
    let env = Env::new();
    let tenant = "11111111-1111-4111-8111-111111111111";
    let id = env
        .reg
        .create_with_content(
            &who(),
            "document",
            &json!({}),
            Some(tenant),
            NewContent {
                name: "body",
                size: 5,
                source: &mut &b"hello"[..],
            },
        )
        .unwrap();
    let mut reader = env
        .reg
        .open_content_in_tenant(&who(), tenant, &id, "body")
        .unwrap()
        .unwrap();
    assert_eq!(drain(&mut reader).0, b"hello");
}

#[test]
fn content_stored_whole_reads_through_the_stream_unchanged() {
    let env = Env::new();
    // Longer than two chunks, with characters of more than one byte, so a piece boundary falls inside one.
    let long = "é€x".repeat(CHUNK_LEN / 2);
    assert!(long.len() > 2 * CHUNK_LEN);
    let created = |props: &Value| {
        env.reg
            .create(&Accessor::system("test"), "document", props, None)
            .unwrap()
    };
    let id = created(&json!({"title": "plain title", "body": long, "scan": "", "pages": 3}));
    for (name, expected) in [
        ("body", long.as_str()),
        // A property that is not sensitive, stored in the clear.
        ("title", "plain title"),
        ("scan", ""),
    ] {
        let mut reader = open(&env, &id, name);
        assert_eq!(reader.size(), expected.len() as u64, "{name}");
        let (got, end) = drain(&mut reader);
        end.unwrap();
        assert!(got == expected.as_bytes(), "{name}");
    }
    // The read changed nothing, and was audited.
    let entity = env.reg.get(&who(), &id).unwrap().unwrap();
    assert_eq!(entity.version, 1);
    assert_eq!(entity.properties["body"], Value::String(long.clone()));
    assert_eq!(env.count("select count(*)::text from entity_content"), 0);
    assert_eq!(
        env.audit_of(&id).iter().filter(|e| e.0 == "read").count(),
        4
    );

    assert!(env
        .reg
        .open_content(&who(), &id, "absent")
        .unwrap()
        .is_none());
    let e = env.reg.open_content(&who(), &id, "pages").unwrap_err();
    assert!(
        matches!(e, DataError::BadInput(m) if m.contains("not a string")),
        "{e:?}"
    );

    // A value left in the clear where an envelope belongs is not yielded.
    env.tamper(
        "update entities set properties = jsonb_set(properties, '{body}', '\"planted\"') where id = $1::uuid",
        &[Some(&id)],
    );
    let e = env.reg.open_content(&who(), &id, "body").unwrap_err();
    assert!(matches!(e, DataError::Corrupt(_)), "{e:?}");

    // A name that is both a property and chunked content is refused rather than choosing one.
    let chunked = env.store(5, &mut &b"hello"[..]).unwrap();
    let entity = env.reg.get(&who(), &chunked).unwrap().unwrap();
    assert!(env
        .reg
        .update(
            &who(),
            &chunked,
            &json!({"body": "second copy"}),
            entity.version
        )
        .unwrap());
    let e = env.reg.open_content(&who(), &chunked, "body").unwrap_err();
    assert!(
        matches!(e, DataError::Corrupt(m) if m.contains("both")),
        "{e:?}"
    );
}

struct Failing(usize);

impl Read for Failing {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.0 == 0 {
            return Err(std::io::Error::other("upload dropped"));
        }
        let n = buf.len().min(self.0);
        buf[..n].fill(1);
        self.0 -= n;
        Ok(n)
    }
}

#[test]
fn a_write_that_does_not_finish_stores_nothing() {
    let env = Env::new();
    let nothing = || {
        for table in ["entities", "entity_content", "entity_content_chunks"] {
            assert_eq!(
                env.count(&format!("select count(*)::text from {table}")),
                0,
                "{table}"
            );
        }
    };
    // Two whole chunks arrive, then the source fails.
    let e = env
        .store(SIZE, &mut Failing(2 * CHUNK_LEN + 10))
        .unwrap_err();
    assert!(
        matches!(&e, DataError::Source(io) if io.to_string() == "upload dropped"),
        "{e:?}"
    );
    nothing();
    let e = env.store(SIZE, &mut pattern(SIZE - 1)).unwrap_err();
    assert!(
        matches!(e, DataError::BadInput(m) if m.contains("ended before")),
        "{e:?}"
    );
    nothing();
    for declared in [0, SIZE - 1] {
        let e = env.store(declared, &mut pattern(SIZE)).unwrap_err();
        assert!(
            matches!(e, DataError::BadInput(m) if m.contains("longer than")),
            "{declared}: {e:?}"
        );
        nothing();
    }
    let e = env.store(u64::MAX, &mut pattern(1)).unwrap_err();
    assert!(
        matches!(e, DataError::BadInput(m) if m.contains("too large")),
        "{e:?}"
    );

    // Refused before anything is read: a name that is not sensitive, content given twice, and invalid properties.
    let refused = |props: Value, name: &str| {
        let mut source = pattern(3);
        let e = env
            .reg
            .create_with_content(
                &who(),
                "document",
                &props,
                None,
                NewContent {
                    name,
                    size: 3,
                    source: &mut source,
                },
            )
            .unwrap_err();
        assert_eq!(source.at, 0);
        e.to_string()
    };
    assert!(refused(json!({}), "title").contains("sensitive"));
    assert!(refused(json!({"body": "x"}), "body").contains("both"));
    assert!(refused(json!({"title": 7}), "body").contains("invalid entity"));
    nothing();
}

#[test]
fn reencrypt_stale_moves_chunks_to_the_new_key() {
    let env = Env::new();
    let ids = [SIZE, 9].map(|size| env.store(size, &mut pattern(size)).unwrap());
    let both = Arc::new(Kms::new(vec![(1, [5u8; 32]), (2, [6u8; 32])]).unwrap());
    let rotating = env.registry_with(both);
    // Neither entity has a sensitive property of its own, so the count is the two contents.
    assert_eq!(
        rotating
            .reencrypt_stale(&Accessor::system("rotation"), "document")
            .unwrap(),
        2
    );
    assert_eq!(
        rotating
            .reencrypt_stale(&Accessor::system("rotation"), "document")
            .unwrap(),
        0
    );
    // A service that holds only the new key reads everything.
    let new_only = env.registry_with(Arc::new(Kms::new(vec![(2, [6u8; 32])]).unwrap()));
    for (id, size) in ids.iter().zip([SIZE, 9]) {
        let mut reader = new_only.open_content(&who(), id, "body").unwrap().unwrap();
        let (got, end) = drain(&mut reader);
        end.unwrap();
        assert!(got == bytes(size));
    }
    // One that holds only the old key says which version it lacks.
    assert_eq!(env.kms.versions(), [1]);
    let (got, end) = drain(&mut open(&env, &ids[1], "body"));
    assert!(got.is_empty());
    assert!(matches!(
        end,
        Err(DataError::Chunk {
            fault: ChunkFault::Rejected(KmsError::UnknownKeyVersion(2)),
            ..
        })
    ));

    // A row that does not start as an envelope fails its own type's rotation by name, and no other type's.
    env.reg
        .register_type(
            &Accessor::system("test"),
            "memo",
            &json!({"type": "object"}),
            &["text"],
            Some("memo-key"),
        )
        .unwrap();
    env.tamper(
        "update entity_content_chunks set envelope = '!' where idx = 0 and content_id = (select content_id from entity_content where entity_id = $1::uuid)",
        &[Some(&ids[1])],
    );
    let rotation = Accessor::system("rotation");
    assert_eq!(rotating.reencrypt_stale(&rotation, "memo").unwrap(), 0);
    let e = rotating.reencrypt_stale(&rotation, "document").unwrap_err();
    assert!(
        matches!(
            e,
            DataError::Chunk {
                index: 0,
                fault: ChunkFault::Rejected(KmsError::BadEnvelope),
                ..
            }
        ),
        "{e:?}"
    );
}

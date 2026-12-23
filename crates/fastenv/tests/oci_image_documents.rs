//! The seven recorded OCI image documents, byte for byte from a real registry, parsed with
//! `fastenv::oci_image`, and the refusals and acceptances of each read field.
//!
//! Each fixture is named by its own sha256. The extension keeps formatters off the bytes.
//!
//! Canonical docs: melt/docs/decisions.md (2026-12-17, "cut oci-spec"),
//! melt/docs/design/runtime.md ("Crates bought, not built").

use fastenv::oci_image::{Descriptor, ImageConfiguration, ImageIndex, ImageManifest};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const OCI_LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const DOCKER_INDEX: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";
const DOCKER_LAYER: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";

/// sha256 and bytes.
const DOCKER_INDEX_DOC: (&str, &[u8]) = (
    "d6db42a4fc258fec0948b1ae7b579fd06947cc92087c162ec0597972a6c36850",
    include_bytes!(
        "fixtures/oci/d6db42a4fc258fec0948b1ae7b579fd06947cc92087c162ec0597972a6c36850.blob"
    ),
);
/// sha256 and bytes.
const DOCKER_MANIFEST_DOC: (&str, &[u8]) = (
    "beb3cfe6ec697592164a60515d7bd9164f3f29170b02e83e8defabdfe3da2c1d",
    include_bytes!(
        "fixtures/oci/beb3cfe6ec697592164a60515d7bd9164f3f29170b02e83e8defabdfe3da2c1d.blob"
    ),
);
/// sha256 and bytes.
const DOCKER_CONFIG_DOC: (&str, &[u8]) = (
    "f5fca47c13932f010ebfce59994709fad0f66382b93b15d242515194c085a8f1",
    include_bytes!(
        "fixtures/oci/f5fca47c13932f010ebfce59994709fad0f66382b93b15d242515194c085a8f1.blob"
    ),
);
/// sha256 and bytes.
const OCI_INDEX_DOC: (&str, &[u8]) = (
    "294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6",
    include_bytes!(
        "fixtures/oci/294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6.blob"
    ),
);
/// sha256 and bytes.
const OCI_MANIFEST_DOC: (&str, &[u8]) = (
    "d56c381f961d307a21b3ca004cf1e3910f106644aefb1f43e654c8a56c4fd395",
    include_bytes!(
        "fixtures/oci/d56c381f961d307a21b3ca004cf1e3910f106644aefb1f43e654c8a56c4fd395.blob"
    ),
);
/// sha256 and bytes.
const OCI_CONFIG_DOC: (&str, &[u8]) = (
    "320994c3b997e2ec6433f717f153e108023c5bec8fefa8d76b83451d16d05ea8",
    include_bytes!(
        "fixtures/oci/320994c3b997e2ec6433f717f153e108023c5bec8fefa8d76b83451d16d05ea8.blob"
    ),
);
/// sha256 and bytes.
const POSTGRES_CONFIG_DOC: (&str, &[u8]) = (
    "275447c94b11b151decd1f29877965301d5a77032037c46de93d990f739f00a9",
    include_bytes!(
        "fixtures/oci/275447c94b11b151decd1f29877965301d5a77032037c46de93d990f739f00a9.blob"
    ),
);

const DOCUMENTS: [(&str, &[u8]); 7] = [
    DOCKER_INDEX_DOC,
    DOCKER_MANIFEST_DOC,
    DOCKER_CONFIG_DOC,
    OCI_INDEX_DOC,
    OCI_MANIFEST_DOC,
    OCI_CONFIG_DOC,
    POSTGRES_CONFIG_DOC,
];

/// A descriptor as (media type, digest, size, platform as "os/architecture").
type Row<'a> = (&'a str, &'a str, u64, Option<&'a str>);

fn parse<T: DeserializeOwned>(doc: (&str, &[u8])) -> T {
    serde_json::from_slice(doc.1).unwrap_or_else(|e| panic!("{}: {e}", doc.0))
}

fn assert_rows(found: &[Descriptor], want: &[Row<'_>]) {
    let found: Vec<_> = found
        .iter()
        .map(|d| {
            (
                d.media_type.as_str(),
                d.digest.as_str(),
                d.size,
                d.platform
                    .as_ref()
                    .map(|p| format!("{}/{}", p.os, p.architecture)),
            )
        })
        .collect();
    let want: Vec<_> = want
        .iter()
        .map(|r| (r.0, r.1, r.2, r.3.map(str::to_owned)))
        .collect();
    assert_eq!(found, want);
}

#[test]
fn every_fixture_still_has_the_bytes_its_name_says() {
    for (name, bytes) in DOCUMENTS {
        assert_eq!(hex::encode(Sha256::digest(bytes)), name);
    }
}

#[test]
fn the_recorded_indexes_parse() {
    let index: ImageIndex = parse(DOCKER_INDEX_DOC);
    assert_eq!(index.schema_version, 2);
    assert_eq!(index.media_type.as_deref(), Some(DOCKER_INDEX));
    assert_rows(
        &index.manifests,
        &[
            (
                DOCKER_MANIFEST,
                "sha256:2c860adb6c256598f0c1e444365bd6ec5a3f3d911d8550276d03f271cb85832e",
                1876,
                Some("linux/arm64"),
            ),
            (
                DOCKER_MANIFEST,
                "sha256:beb3cfe6ec697592164a60515d7bd9164f3f29170b02e83e8defabdfe3da2c1d",
                1876,
                Some("linux/amd64"),
            ),
        ],
    );
    let index: ImageIndex = parse(OCI_INDEX_DOC);
    assert_eq!(index.schema_version, 2);
    assert_eq!(index.media_type.as_deref(), Some(OCI_INDEX));
    assert_rows(
        &index.manifests,
        &[
            (
                OCI_MANIFEST,
                "sha256:d56c381f961d307a21b3ca004cf1e3910f106644aefb1f43e654c8a56c4fd395",
                1022,
                Some("linux/amd64"),
            ),
            (
                OCI_MANIFEST,
                "sha256:350f747a86e8774d359a4f452dec12a2585e73bf072e71c5f628455843b88c71",
                838,
                Some("unknown/unknown"),
            ),
            (
                OCI_MANIFEST,
                "sha256:d3c3fda3e4d3f0fcfc86cf469c6dfbe65017143dde23feb4b11df37c373cdc76",
                1023,
                Some("linux/arm"),
            ),
            (
                OCI_MANIFEST,
                "sha256:e1ca081cf7a9d7260dca29eedf497144adacc81cbdf0afd3f7402f7df5c5c12e",
                566,
                Some("unknown/unknown"),
            ),
            (
                OCI_MANIFEST,
                "sha256:0a13654ecd9b19a728f0bee49d7245ffcd9b9f31ed8d69fe8753e39a8432bda2",
                1023,
                Some("linux/arm"),
            ),
            (
                OCI_MANIFEST,
                "sha256:01d8e8fcca000e1455ca02632ace4f5c70c87f74fe28558328f9bd463a3bd2ac",
                838,
                Some("unknown/unknown"),
            ),
            (
                OCI_MANIFEST,
                "sha256:260479a1cfaf304c4c20da7f8405d3ce313513dcd534bb743257bdd2fe0f3e2d",
                1025,
                Some("linux/arm64"),
            ),
            (
                OCI_MANIFEST,
                "sha256:ecc9a3031ac9bafed188097b6e65f328f5bf95f032d5e30030532cb259c6e006",
                838,
                Some("unknown/unknown"),
            ),
            (
                OCI_MANIFEST,
                "sha256:c54a80678a9e7a744b39d478329d5eb8e568c2e0321defd14cab57047557e202",
                1018,
                Some("linux/386"),
            ),
            (
                OCI_MANIFEST,
                "sha256:5a8286dbe5f664111c93bc90b0105176872eede2a3af9512aeb4cc1c390af9d0",
                838,
                Some("unknown/unknown"),
            ),
            (
                OCI_MANIFEST,
                "sha256:f34b729ba6dc5bcd147ff99af45f81c1bc68ab619067c39cafd19327dd04b7db",
                1025,
                Some("linux/ppc64le"),
            ),
            (
                OCI_MANIFEST,
                "sha256:f627e01635bd94bbe4f6d438dd53476a3163e53730a83d1f0ea23ebd426a9acd",
                838,
                Some("unknown/unknown"),
            ),
            (
                OCI_MANIFEST,
                "sha256:1320e86f94641acc6c531e0519ca4285f1882612d52c654dfa4f1bb65b48a04f",
                1025,
                Some("linux/riscv64"),
            ),
            (
                OCI_MANIFEST,
                "sha256:ec6f2ae075c1023fbf18e7224a3c0984295f83c31e9311ddb3292c604699f9e5",
                838,
                Some("unknown/unknown"),
            ),
            (
                OCI_MANIFEST,
                "sha256:ce2789264b55ef57693ad3aebc95d4ee9e46288f769f43ab5f37554853502289",
                1021,
                Some("linux/s390x"),
            ),
            (
                OCI_MANIFEST,
                "sha256:d72add410491397eebc3bc51264ba20500f329d198cdc729a16c693eb6643b68",
                838,
                Some("unknown/unknown"),
            ),
        ],
    );
}

#[test]
fn the_recorded_manifests_parse() {
    let manifest: ImageManifest = parse(DOCKER_MANIFEST_DOC);
    assert_eq!(manifest.schema_version, 2);
    assert_eq!(manifest.media_type.as_deref(), Some(DOCKER_MANIFEST));
    assert_rows(
        std::slice::from_ref(&manifest.config),
        &[(
            DOCKER_CONFIG,
            "sha256:f5fca47c13932f010ebfce59994709fad0f66382b93b15d242515194c085a8f1",
            7104,
            None,
        )],
    );
    assert_rows(
        &manifest.layers,
        &[
            (
                DOCKER_LAYER,
                "sha256:6414378b647780fee8fd903ddb9541d134a1947ce092d08bdeb23a54cb3684ac",
                29535688,
                None,
            ),
            (
                DOCKER_LAYER,
                "sha256:62c354ba67dd68618596fe94ad23c443f0f30ff3b88264a1196cd4f922dbfe34",
                72906501,
                None,
            ),
            (
                DOCKER_LAYER,
                "sha256:d64eb01197d996082f4cdb7fc552e6322cd8e555f245220cb3a43ee794ed1a15",
                1241,
                None,
            ),
            (
                DOCKER_LAYER,
                "sha256:d12b64f61b18115f81ba4a063d943a12c0ef0dd1df87462bc835db169c2c24a3",
                8896570,
                None,
            ),
            (
                DOCKER_LAYER,
                "sha256:92a5097098f8217b749d142e6859d21de270593616643f8f35201cebce52bc06",
                2866,
                None,
            ),
            (
                DOCKER_LAYER,
                "sha256:2406642d9a99225514aaec8ed9c26d80cdaec193515b4afd8a730087e3412a0b",
                256,
                None,
            ),
            (
                DOCKER_LAYER,
                "sha256:e82dbd156596302c67bb21b5ce3e6c89aebec2d9cb5cdb5e86a3717d6b386348",
                8899591,
                None,
            ),
            (
                DOCKER_LAYER,
                "sha256:4f4fb700ef54461cfa02571ae0db9a0dc1e0cdb5577484a6d75e68dc38e8acc1",
                32,
                None,
            ),
        ],
    );
    let manifest: ImageManifest = parse(OCI_MANIFEST_DOC);
    assert_eq!(manifest.schema_version, 2);
    assert_eq!(manifest.media_type.as_deref(), Some(OCI_MANIFEST));
    assert_rows(
        std::slice::from_ref(&manifest.config),
        &[(
            OCI_CONFIG,
            "sha256:320994c3b997e2ec6433f717f153e108023c5bec8fefa8d76b83451d16d05ea8",
            611,
            None,
        )],
    );
    assert_rows(
        &manifest.layers,
        &[(
            OCI_LAYER,
            "sha256:e2de96513ba9eb53b431787ec8a65cdde380ac4772a3e4c4b714dcfde2a102b5",
            3849738,
            None,
        )],
    );
}

#[test]
fn the_recorded_configurations_parse() {
    let image: ImageConfiguration = parse(DOCKER_CONFIG_DOC);
    assert_eq!(image.architecture, "amd64");
    assert_eq!(image.os, "linux");
    assert_eq!(image.rootfs.kind, "layers");
    assert_eq!(image.rootfs.diff_ids.len(), 8);
    let config = image.config.expect("a config object");
    assert_eq!(config.user.as_deref(), Some("greenmail"));
    assert_eq!(config.env, Some(vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(), "LANG=en_US.UTF-8".to_owned(), "LANGUAGE=en_US:en".to_owned(), "LC_ALL=en_US.UTF-8".to_owned(), "JAVA_HOME=/usr/lib/jvm/zulu11".to_owned(), "JAVA_OPTS=-Djava.net.preferIPv4Stack=true".to_owned(), "GREENMAIL_OPTS=-Dgreenmail.setup.test.all     -Dgreenmail.hostname=0.0.0.0     -Dgreenmail.tls.keystore.file=/home/greenmail/greenmail.p12     -Dgreenmail.tls.keystore.password=changeit     -Dgreenmail.auth.disabled".to_owned()]));
    assert_eq!(
        config.entrypoint,
        Some(vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "/home/greenmail/run_greenmail.sh".to_owned()
        ])
    );
    assert_eq!(config.cmd, None);
    assert_eq!(config.working_dir.as_deref(), Some("/home/greenmail"));
    assert_eq!(config.volumes, None);
    let image: ImageConfiguration = parse(OCI_CONFIG_DOC);
    assert_eq!(image.architecture, "amd64");
    assert_eq!(image.os, "linux");
    assert_eq!(image.rootfs.kind, "layers");
    assert_eq!(image.rootfs.diff_ids.len(), 1);
    let config = image.config.expect("a config object");
    assert_eq!(config.user.as_deref(), None);
    assert_eq!(
        config.env,
        Some(vec![
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned()
        ])
    );
    assert_eq!(config.entrypoint, None);
    assert_eq!(config.cmd, Some(vec!["/bin/sh".to_owned()]));
    assert_eq!(config.working_dir.as_deref(), Some("/"));
    assert_eq!(config.volumes, None);
    let image: ImageConfiguration = parse(POSTGRES_CONFIG_DOC);
    assert_eq!(image.architecture, "amd64");
    assert_eq!(image.os, "linux");
    assert_eq!(image.rootfs.kind, "layers");
    assert_eq!(image.rootfs.diff_ids.len(), 14);
    let config = image.config.expect("a config object");
    assert_eq!(config.user.as_deref(), None);
    assert_eq!(config.env, Some(vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/usr/lib/postgresql/16/bin".to_owned(), "GOSU_VERSION=1.19".to_owned(), "LANG=en_US.utf8".to_owned(), "PG_MAJOR=16".to_owned(), "PG_VERSION=16.15-1.pgdg13+2".to_owned(), "PGDATA=/var/lib/postgresql/data".to_owned()]));
    assert_eq!(
        config.entrypoint,
        Some(vec!["docker-entrypoint.sh".to_owned()])
    );
    assert_eq!(config.cmd, Some(vec!["postgres".to_owned()]));
    assert_eq!(config.working_dir.as_deref(), None);
    assert_eq!(
        config.volumes,
        Some(vec!["/var/lib/postgresql/data".to_owned()])
    );
}
// ---- one change at a time ----------------------------------------------------------------------

/// Which of the three documents a text is read as.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Index,
    Manifest,
    Config,
}

/// Every recorded document with its kind.
const KINDS: [((&str, &[u8]), Kind); 7] = [
    (DOCKER_INDEX_DOC, Kind::Index),
    (DOCKER_MANIFEST_DOC, Kind::Manifest),
    (DOCKER_CONFIG_DOC, Kind::Config),
    (OCI_INDEX_DOC, Kind::Index),
    (OCI_MANIFEST_DOC, Kind::Manifest),
    (OCI_CONFIG_DOC, Kind::Config),
    (POSTGRES_CONFIG_DOC, Kind::Config),
];

fn accepts(kind: Kind, text: &str) -> Result<(), String> {
    let bytes = text.as_bytes();
    match kind {
        Kind::Index => serde_json::from_slice::<ImageIndex>(bytes).map(drop),
        Kind::Manifest => serde_json::from_slice::<ImageManifest>(bytes).map(drop),
        Kind::Config => serde_json::from_slice::<ImageConfiguration>(bytes).map(drop),
    }
    .map_err(|e| e.to_string())
}

/// The object at `pointer`, made when it is absent.
fn object<'a>(doc: &'a mut Value, pointer: &str) -> &'a mut serde_json::Map<String, Value> {
    doc.pointer_mut(pointer)
        .and_then(Value::as_object_mut)
        .unwrap_or_else(|| panic!("no object at {pointer:?}"))
}

/// The pointers to the descriptors of a document.
fn descriptors(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Index => &["/manifests/0"],
        Kind::Manifest => &["/config", "/layers/0"],
        Kind::Config => &[],
    }
}

/// One value to put at `key` of the object at `pointer`. `None` removes the key.
struct Change {
    pointer: String,
    key: &'static str,
    value: Option<Value>,
}

fn change(pointer: &str, key: &'static str, value: Option<Value>) -> Change {
    Change {
        pointer: pointer.to_owned(),
        key,
        value,
    }
}

fn apply(doc: &Value, c: &Change) -> String {
    let mut doc = doc.clone();
    let target = object(&mut doc, &c.pointer);
    match &c.value {
        Some(v) => {
            target.insert(c.key.to_owned(), v.clone());
        }
        None => {
            target.remove(c.key);
        }
    }
    doc.to_string()
}

/// A marker key that is renamed to `key` after serializing, so the object holds `key` twice.
fn repeated(doc: &Value, pointer: &str, key: &str) -> String {
    let mut doc = doc.clone();
    let target = object(&mut doc, pointer);
    let value = target
        .get(key)
        .unwrap_or_else(|| panic!("{key} is absent at {pointer:?}"))
        .clone();
    target.insert("zz-repeated".to_owned(), value);
    let text = doc.to_string();
    assert_eq!(text.matches("\"zz-repeated\"").count(), 1);
    text.replace("\"zz-repeated\"", &format!("\"{key}\""))
}

/// The wrong values of a required field: absent, null, and each value of another type.
fn missing_or_wrong(pointer: &str, key: &'static str, wrong: &[Value]) -> Vec<Change> {
    let mut out = vec![
        change(pointer, key, None),
        change(pointer, key, Some(Value::Null)),
    ];
    out.extend(wrong.iter().map(|v| change(pointer, key, Some(v.clone()))));
    out
}

fn refusals(kind: Kind) -> Vec<Change> {
    let not_a_string = [json!(1), json!(true), json!({})];
    let not_an_integer = [json!("2"), json!(2.5), json!(-1), json!({})];
    let not_an_array = [json!("x"), json!(1)];
    let mut out = Vec::new();
    match kind {
        Kind::Index => {
            out.extend(missing_or_wrong("", "schemaVersion", &not_an_integer));
            out.extend(missing_or_wrong("", "manifests", &not_an_array));
            out.extend(
                not_a_string
                    .iter()
                    .map(|v| change("", "mediaType", Some(v.clone()))),
            );
        }
        Kind::Manifest => {
            out.extend(missing_or_wrong("", "schemaVersion", &not_an_integer));
            out.extend(missing_or_wrong("", "config", &not_an_array));
            out.extend(missing_or_wrong("", "layers", &not_an_array));
            out.extend(
                not_a_string
                    .iter()
                    .map(|v| change("", "mediaType", Some(v.clone()))),
            );
        }
        Kind::Config => {
            for key in ["architecture", "os"] {
                out.extend(missing_or_wrong("", key, &not_a_string));
            }
            out.extend(missing_or_wrong("", "rootfs", &not_an_array));
            out.extend(missing_or_wrong("/rootfs", "type", &not_a_string));
            out.extend(missing_or_wrong("/rootfs", "diff_ids", &not_an_array));
            out.push(change("", "config", Some(json!("x"))));
            for key in ["User", "WorkingDir"] {
                out.extend(
                    [json!(1), json!([]), json!({})].map(|v| change("/config", key, Some(v))),
                );
            }
            for key in ["Env", "Entrypoint", "Cmd"] {
                out.extend(
                    [json!("a"), json!(1), json!({}), json!([1]), json!([null])]
                        .map(|v| change("/config", key, Some(v))),
                );
            }
            out.extend(
                [
                    json!("/data"),
                    json!(1),
                    json!({"/data": null}),
                    json!({"/data": "x"}),
                    json!({"/data": 1}),
                ]
                .map(|v| change("/config", "Volumes", Some(v))),
            );
        }
    }
    for d in descriptors(kind) {
        out.extend(missing_or_wrong(d, "mediaType", &not_a_string));
        out.extend(missing_or_wrong(d, "digest", &not_a_string));
        out.push(change(d, "digest", Some(json!("sha256:short"))));
        out.push(change(d, "digest", Some(json!("../../etc"))));
        out.extend(missing_or_wrong(
            d,
            "size",
            &[json!("1"), json!(1.5), json!(-1)],
        ));
        // One over u64::MAX.
        let over: Value = serde_json::from_str("18446744073709551616").unwrap();
        out.push(change(d, "size", Some(over)));
        for platform in [
            json!("linux/amd64"),
            json!({}),
            json!({"os": "linux"}),
            json!({"architecture": "amd64"}),
            json!({"os": null, "architecture": "amd64"}),
            json!({"os": "linux", "architecture": null}),
            json!({"os": 1, "architecture": "amd64"}),
            json!({"os": "linux", "architecture": 1}),
        ] {
            out.push(change(d, "platform", Some(platform)));
        }
    }
    out
}

/// The `(object, key)` pairs that are read, so a repeat of one refuses the document.
fn read_keys(kind: Kind, doc: &Value) -> Vec<(&'static str, &'static str)> {
    let mut out: Vec<(&str, &str)> = match kind {
        Kind::Index => vec![("", "schemaVersion"), ("", "mediaType"), ("", "manifests")],
        Kind::Manifest => vec![
            ("", "schemaVersion"),
            ("", "mediaType"),
            ("", "config"),
            ("", "layers"),
        ],
        Kind::Config => vec![
            ("", "architecture"),
            ("", "os"),
            ("", "rootfs"),
            ("", "config"),
            ("/rootfs", "type"),
            ("/rootfs", "diff_ids"),
        ],
    };
    for d in descriptors(kind) {
        out.extend([(*d, "mediaType"), (*d, "digest"), (*d, "size")]);
    }
    if let Kind::Index = kind {
        out.push(("/manifests/0", "platform"));
        out.push(("/manifests/0/platform", "os"));
        out.push(("/manifests/0/platform", "architecture"));
    }
    if let Kind::Config = kind {
        for key in ["User", "Env", "Entrypoint", "Cmd", "WorkingDir", "Volumes"] {
            if doc["config"].get(key).is_some() {
                out.push(("/config", key));
            }
        }
    }
    out
}

#[test]
fn one_wrong_read_field_refuses_the_document() {
    for (doc, kind) in KINDS {
        let text = std::str::from_utf8(doc.1).unwrap();
        let value: Value = serde_json::from_str(text).unwrap();
        // The unchanged document parses, as recorded and as written again.
        accepts(kind, text).unwrap();
        accepts(kind, &value.to_string()).unwrap();

        for c in refusals(kind) {
            let changed = apply(&value, &c);
            assert!(
                accepts(kind, &changed).is_err(),
                "{kind:?} {}: {}/{} = {:?} parsed",
                doc.0,
                c.pointer,
                c.key,
                c.value
            );
        }
        for (pointer, key) in read_keys(kind, &value) {
            assert!(
                accepts(kind, &repeated(&value, pointer, key)).is_err(),
                "{kind:?} {}: {pointer}/{key} repeated parsed",
                doc.0
            );
        }
        for tail in ["x", " {}", " 1"] {
            assert!(
                accepts(kind, &format!("{text}{tail}")).is_err(),
                "{kind:?} {}: bytes after the document parsed",
                doc.0
            );
        }
    }
}

#[test]
fn absent_optional_fields_unknown_fields_and_unread_fields_are_accepted() {
    for (doc, kind) in KINDS {
        let value: Value = serde_json::from_slice(doc.1).unwrap();
        let wrong = json!(17);
        let mut changes = vec![
            change("", "x-unknown", Some(json!({"a": [1]}))),
            change("", "annotations", Some(wrong.clone())),
            change("", "artifactType", Some(wrong.clone())),
            change("", "subject", Some(wrong.clone())),
        ];
        match kind {
            Kind::Index | Kind::Manifest => {
                changes.push(change("", "mediaType", None));
                changes.push(change("", "mediaType", Some(Value::Null)));
                changes.push(change("", "schemaVersion", Some(json!(1))));
            }
            Kind::Config => {
                for key in [
                    "created",
                    "author",
                    "os.version",
                    "os.features",
                    "variant",
                    "history",
                ] {
                    changes.push(change("", key, Some(wrong.clone())));
                }
                changes.push(change("", "config", None));
                changes.push(change("", "config", Some(Value::Null)));
                for key in ["User", "Env", "Entrypoint", "Cmd", "WorkingDir", "Volumes"] {
                    changes.push(change("/config", key, None));
                    changes.push(change("/config", key, Some(Value::Null)));
                }
                for key in ["ExposedPorts", "Labels", "StopSignal"] {
                    changes.push(change("/config", key, Some(wrong.clone())));
                }
                changes.push(change("/config", "Healthcheck", Some(json!({"Test": []}))));
                changes.push(change("/config", "OnBuild", Some(Value::Null)));
                changes.push(change("/config", "x-unknown", Some(wrong.clone())));
            }
        }
        for d in descriptors(kind) {
            for key in ["urls", "annotations", "data", "artifactType", "x-unknown"] {
                changes.push(change(d, key, Some(wrong.clone())));
            }
            changes.push(change(d, "platform", None));
            changes.push(change(d, "platform", Some(Value::Null)));
            for key in ["variant", "os.version", "os.features", "features"] {
                let mut platform = json!({"os": "linux", "architecture": "amd64"});
                platform[key] = wrong.clone();
                changes.push(change(d, "platform", Some(platform)));
            }
        }
        for c in changes {
            accepts(kind, &apply(&value, &c)).unwrap_or_else(|e| {
                panic!(
                    "{kind:?} {}: {}/{} = {:?}: {e}",
                    doc.0, c.pointer, c.key, c.value
                )
            });
        }
    }
}

#[test]
fn an_unread_key_may_repeat_and_a_foreign_sha512_entry_does_not_refuse_the_index() {
    let value: Value = serde_json::from_slice(OCI_INDEX_DOC.1).unwrap();
    accepts(
        Kind::Index,
        &repeated(&value, "/manifests/0", "annotations"),
    )
    .unwrap();

    let mut index = value;
    let foreign = format!("sha512:{}", "a".repeat(128));
    object(&mut index, "/manifests/2").insert("digest".to_owned(), json!(foreign));
    let parsed: ImageIndex = serde_json::from_str(&index.to_string()).unwrap();
    assert_eq!(parsed.manifests[2].digest.as_str(), foreign);
}

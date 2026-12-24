//! Shared test helpers: an OCI image layout builder, the static hello-service binary, and, for the tests that
//! launch containers, a root check and a tmpfs runtime root.
#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use flate2::write::GzEncoder;
use melt_runtime::{Digest, ImageRef};
use serde_json::json;

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A per-process counter plus the clock, so a name never repeats even when a killed run left its directories
/// behind and a later run gets the same PID.
fn unique() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{}-{nanos:x}", SEQ.fetch_add(1, Ordering::Relaxed))
}

/// A directory removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!(
            "melt-runtime-{tag}-{}-{}",
            std::process::id(),
            unique()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub enum Entry {
    Dir(&'static str),
    File(String, Vec<u8>, u32),
    /// An OCI whiteout for the path (a `.wh.` file next to it).
    Whiteout(&'static str),
    /// An OCI opaque marker inside the directory.
    Opaque(&'static str),
    /// A symbolic link at the path, pointing at the target.
    Symlink(&'static str, &'static str),
}

pub fn file(path: &str, bytes: &[u8], mode: u32) -> Entry {
    Entry::File(path.to_string(), bytes.to_vec(), mode)
}

/// The uncompressed tar of one layer.
pub fn layer_tar(entries: &[Entry]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut add = |path: &str, data: &[u8], mode: u32, kind: tar::EntryType, link: Option<&str>| {
        let mut h = tar::Header::new_ustar();
        h.set_path(path).unwrap();
        h.set_mode(mode);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_size(data.len() as u64);
        h.set_entry_type(kind);
        if let Some(l) = link {
            h.set_link_name(l).unwrap();
        }
        h.set_cksum();
        b.append(&h, data).unwrap();
    };
    for e in entries {
        match e {
            Entry::Dir(p) => add(p, &[], 0o755, tar::EntryType::Directory, None),
            Entry::File(p, data, mode) => add(p, data, *mode, tar::EntryType::Regular, None),
            Entry::Whiteout(p) => {
                let (dir, name) = p.rsplit_once('/').unwrap_or(("", p));
                let path = if dir.is_empty() {
                    format!(".wh.{name}")
                } else {
                    format!("{dir}/.wh.{name}")
                };
                add(&path, &[], 0o644, tar::EntryType::Regular, None)
            }
            Entry::Symlink(p, target) => add(p, &[], 0o777, tar::EntryType::Symlink, Some(target)),
            Entry::Opaque(dir) => add(
                &format!("{dir}/.wh..wh..opq"),
                &[],
                0o644,
                tar::EntryType::Regular,
                None,
            ),
        }
    }
    b.into_inner().unwrap()
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

pub fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

pub struct Image {
    pub layers: Vec<Vec<Entry>>,
    pub entrypoint: Vec<String>,
    /// The config's `Cmd` and `WorkingDir`. Empty writes neither.
    pub cmd: Vec<String>,
    pub working_dir: String,
    pub env: Vec<String>,
    pub user: String,
    /// The paths of the config's `Volumes`. Empty writes no `Volumes`.
    pub volumes: Vec<String>,
    /// The `org.opencontainers.image.ref.name` written into `index.json`.
    pub tag: Option<String>,
    pub layer_media_type: &'static str,
}

impl Image {
    pub fn new(layers: Vec<Vec<Entry>>) -> Image {
        Image {
            layers,
            entrypoint: vec![],
            cmd: vec![],
            working_dir: String::new(),
            env: vec![],
            user: String::new(),
            volumes: vec![],
            tag: None,
            layer_media_type: "application/vnd.oci.image.layer.v1.tar+gzip",
        }
    }
}

pub struct Built {
    pub digest: Digest,
    pub config: Digest,
    pub layers: Vec<Digest>,
}

impl Built {
    pub fn reference(&self, name: &str) -> ImageRef {
        ImageRef::parse(&format!("{name}@{}", self.digest)).unwrap()
    }
}

/// Write a blob into a layout and return its digest and size.
pub fn put_blob(layout: &Path, bytes: &[u8]) -> (Digest, u64) {
    let d = Digest::of(bytes);
    let dir = layout.join("blobs/sha256");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(d.hex()), bytes).unwrap();
    (d, bytes.len() as u64)
}

/// Add `image` to the OCI image layout at `layout`, creating the layout if needed.
pub fn write_image(layout: &Path, image: &Image) -> Built {
    fs::create_dir_all(layout).unwrap();
    fs::write(
        layout.join("oci-layout"),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )
    .unwrap();
    let mut diff_ids = Vec::new();
    let mut layer_descs = Vec::new();
    let mut layer_digests = Vec::new();
    for entries in &image.layers {
        let tar = layer_tar(entries);
        diff_ids.push(Digest::of(&tar).to_string());
        let blob = if image.layer_media_type.ends_with("gzip") {
            gzip(&tar)
        } else {
            tar
        };
        let (d, size) = put_blob(layout, &blob);
        layer_descs.push(
            json!({"mediaType": image.layer_media_type, "digest": d.to_string(), "size": size}),
        );
        layer_digests.push(d);
    }
    let mut config = json!({
        "architecture": host_arch(),
        "os": "linux",
        "config": {
            "Entrypoint": image.entrypoint,
            "Env": image.env,
            "User": image.user,
        },
        "rootfs": {"type": "layers", "diff_ids": diff_ids},
    });
    if !image.cmd.is_empty() {
        config["config"]["Cmd"] = json!(image.cmd);
    }
    if !image.working_dir.is_empty() {
        config["config"]["WorkingDir"] = json!(image.working_dir);
    }
    if !image.volumes.is_empty() {
        config["config"]["Volumes"] = image
            .volumes
            .iter()
            .map(|v| (v.clone(), json!({})))
            .collect::<serde_json::Map<_, _>>()
            .into();
    }
    let config_bytes = serde_json::to_vec(&config).unwrap();
    let (config_digest, config_size) = put_blob(layout, &config_bytes);
    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": config_digest.to_string(),
            "size": config_size,
        },
        "layers": layer_descs,
    });
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let (digest, size) = put_blob(layout, &manifest_bytes);
    let index_path = layout.join("index.json");
    let mut index: serde_json::Value = fs::read(&index_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({"schemaVersion": 2, "manifests": []}));
    let mut desc = json!({
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "digest": digest.to_string(),
        "size": size,
    });
    if let Some(tag) = &image.tag {
        // A tag moves: drop it from any earlier entry.
        for m in index["manifests"].as_array_mut().unwrap() {
            if m["annotations"]["org.opencontainers.image.ref.name"] == json!(tag) {
                m.as_object_mut().unwrap().remove("annotations");
            }
        }
        desc["annotations"] = json!({"org.opencontainers.image.ref.name": tag});
    }
    index["manifests"].as_array_mut().unwrap().push(desc);
    fs::write(&index_path, serde_json::to_vec(&index).unwrap()).unwrap();
    Built {
        digest,
        config: config_digest,
        layers: layer_digests,
    }
}

/// Flip one byte in the middle of a file, keeping its length.
pub fn flip_byte(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    let i = bytes.len() / 2;
    bytes[i] ^= 0xff;
    fs::write(path, bytes).unwrap();
}

/// The hello-service as one static binary, compiled once per test binary.
pub fn hello_binary() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        // Relative to the crate that includes this file, so `melt-cli` can use it too.
        let src = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("../melt-runtime/tests/fixtures/hello_service.rs");
        let out_dir = Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join(format!("hello-{}", std::process::id()));
        fs::create_dir_all(&out_dir).unwrap();
        let out = out_dir.join("hello");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let status = Command::new(&rustc)
            .args([
                "--edition",
                "2021",
                "-C",
                "opt-level=1",
                "-C",
                "panic=abort",
            ])
            .args(["-C", "target-feature=+crt-static", "-o"])
            .arg(&out)
            .arg(&src)
            .status()
            .unwrap_or_else(|e| panic!("cannot run {rustc} to build the hello-service: {e}"));
        assert!(status.success(), "building the static hello-service failed");
        out
    })
}

/// The hello-service image: `/bin/hello` as the entrypoint, plus files the whiteout tests look for.
pub fn hello_image(version: &str) -> Image {
    let bin = fs::read(hello_binary()).unwrap();
    let mut image = Image::new(vec![
        vec![
            Entry::Dir("bin"),
            file("bin/hello", &bin, 0o755),
            Entry::Dir("etc"),
            file("etc/kept.txt", b"kept", 0o644),
            file("etc/gone.txt", b"gone", 0o644),
            Entry::Dir("data"),
            Entry::Dir("data/old"),
            file("data/old/x", b"x", 0o644),
        ],
        vec![
            Entry::Whiteout("etc/gone.txt"),
            Entry::Dir("data"),
            Entry::Opaque("data"),
            file("data/new", b"new", 0o644),
        ],
    ]);
    image.entrypoint = vec!["/bin/hello".into()];
    image.env = vec![format!("HELLO_VERSION={version}"), "PATH=/bin".into()];
    image
}

/// Panic, never skip, when the process cannot launch containers.
pub fn require_root() {
    // SAFETY: geteuid takes no arguments.
    let euid = unsafe { libc::geteuid() };
    assert!(
        euid == 0,
        "these tests cover melt-runtime's root launcher tier, an explicit opt-in. They need root with \
         CAP_SYS_ADMIN, cgroup v2, and overlayfs, and cannot be skipped. The CI image never runs as root, so run \
         them as root on a host that opts in: sudo -E cargo test -p melt-runtime --test launcher --test restart"
    );
}

/// A tmpfs mounted on a fresh directory, unmounted on drop. The runtime root lives here, because overlayfs cannot
/// use an upper directory on the CI container's own overlay root.
pub struct Tmpfs(pub PathBuf);

impl Tmpfs {
    pub fn new(tag: &str) -> Tmpfs {
        let p = std::env::temp_dir().join(format!(
            "melt-runtime-{tag}-{}-{}",
            std::process::id(),
            unique()
        ));
        fs::create_dir_all(&p).unwrap();
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: all arguments are valid C strings.
        let r = unsafe {
            libc::mount(
                c"tmpfs".as_ptr(),
                c.as_ptr(),
                c"tmpfs".as_ptr(),
                0,
                c"mode=755".as_ptr().cast(),
            )
        };
        assert_eq!(
            r,
            0,
            "mount tmpfs at {}: {}",
            p.display(),
            std::io::Error::last_os_error()
        );
        Tmpfs(p)
    }
}

impl Drop for Tmpfs {
    fn drop(&mut self) {
        let c = std::ffi::CString::new(self.0.to_str().unwrap()).unwrap();
        // SAFETY: a valid C string.
        unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) };
        let _ = fs::remove_dir(&self.0);
    }
}

/// A cgroup path for one test, removed on drop.
pub struct TestCgroup(pub PathBuf);

impl TestCgroup {
    pub fn new(tag: &str) -> TestCgroup {
        TestCgroup(PathBuf::from(format!(
            "/sys/fs/cgroup/melt-test-{tag}-{}-{}",
            std::process::id(),
            unique()
        )))
    }
}

impl Drop for TestCgroup {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

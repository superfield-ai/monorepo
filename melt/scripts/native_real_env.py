#!/usr/bin/env python3
"""Produce the native typical-profile real run's inputs on a developer host, and serve its image registry.

Feature `melt-native-typical-real-run-on-host`. Canonical doc: melt/docs/design/deploy.md, "The typical app
profile on the native provider". The wrapper is melt/scripts/native-real-env.sh; read it first.

`build OUT` writes, under OUT (keep it short: the registry socket path is a unix socket address):

- blobs/<hex>: one single-layer image per workload image of the fixture. Each is a flat, deterministic tar
  (sorted, uid 0, mtime 0, no device nodes) made from a public image pinned by digest (PINNED below) plus a
  small overlay this script writes. Its digest is the sha256 of the tar. The postgres overlay adds a start
  script that runs initdb on an empty volume. The app overlay adds /app, a busybox shell script with the
  `seed`, `serve` and `worker` modes the fixture names. Both add /etc/passwd and /etc/group entries for the
  invoking uid and gid, because the job runs as that uid (fastenv-ns maps it one to one) and initdb looks
  itself up. So the digests depend on the host's uid and gid, and are written into the spec, never committed.
- secrets/<name>: random secret files, mode 0400, made fresh by this script. No secret is committed.
- volumes/: the operator volume registry (version 1) with the `pgdata` volume, owned by the first deploy's
  principal and scoped to `typical/postgres`, and the shared read-only `worker-lease` volume the scaled worker's
  lease sockets are bound in (`lease_volume.volume_dir` is its data directory). `reset-volumes OUT` makes them
  empty again before a run.
- pki/: a throwaway CA, the queue API's server identity (api.pem, api.key, for api.internal) and the deploy
  controller's identity (ctl.pem, ctl.key), made with openssl. The test starts the queue API with them.
- typical.yaml: the fixture tests/fixtures/native/typical-app.yaml with the built images, the secret files,
  the relay names below, and the placeholders the test fills (@FASTENV_SOCKET@, @FASTENV_TOKEN@,
  @QUEUE_ADDR@).
- integrations.json: a `fastenv::throwaway::Integrations`: the image cache and the registry socket, the volume
  registry, the worker ceiling, the relay table that carries every egress, ingress and readiness endpoint
  the spec names, and `profile_evidence`: the recorded `native-service` run under OUT/evidence, when one is
  there (the wrapper's `run` records it first with `crates/fastenv/tests/native_service_profile.rs`).

`serve-registry OUT` answers the registry descriptor transport (`fastenv::registry_source`, the wire of
`ctl-registry-descriptor-transport`) on OUT/registry.sock from OUT/blobs. It is a stand-in for ctl's
authorized registry, as `crates/fastenv/tests/registry_live_source.rs` uses one: it checks the protocol, the
kind, the principal against SO_PEERCRED, the grant's expiry and repositories, the policy revision, the digest
shape, and the bytes against the digest, and passes one read-only descriptor by SCM_RIGHTS. It is not ctl's
code. It runs until killed.
"""

import array
import hashlib
import io
import json
import os
import posixpath
import secrets
import socket
import struct
import subprocess
import sys
import tarfile
import time

# The public images the workload images are made from, pinned by digest. A moved tag changes nothing.
PINNED = {
    "postgres": "docker.io/library/postgres:16@sha256:ca0bd484cb98bf4b24eb1010e73fb3fcbd6714d240fbc1a10eea5b7dbecb641d",
    "app": "docker.io/library/busybox:1.36@sha256:73aaf090f3d85aa34ee199857f03fa3a95c8ede2ffd4cc2cdb5b94e566b11662",
}
REPOSITORY = {"postgres": "registry.local/melt-real/postgres", "app": "registry.local/melt-real/app"}
POLICY_REVISION = 1
# The one principal the test enrolls every `melt deploy` as (native_typical_real.rs, `DEPLOY_PRINCIPAL`). The
# deployer reuses its persisted session, and the server refuses a session another principal opened.
DEPLOY_PRINCIPAL = "melt-deploy"
# The scaled worker's lease volume, as the fixture names it (`lease_volume.volume`).
LEASE_VOLUME = "worker-lease"
SECRETS = ["db_admin_password", "db_password", "session_key"]
# Job-side ports. The postgres job listens on 6543 and the api on 8080 (the fixture's health checks). An
# egress listener inside a job must not be another endpoint's job port, so the seed reaches postgres on 5432.
PG_JOB_PORT, API_JOB_PORT, PG_EGRESS_PORT, QUEUE_EGRESS_PORT = 6543, 8080, 5432, 7443
BUFFER = 64 << 10
SLOTS = 8

PG_START = """#!/bin/sh
# Start Postgres on the pgdata volume as the job's own uid. initdb runs once, on an empty volume.
set -eu
D=/var/lib/postgresql/data
if [ ! -s "$D/PG_VERSION" ]; then
  /usr/lib/postgresql/16/bin/initdb -D "$D" -U app_admin --auth=scram-sha-256 \\
    --pwfile=/run/secrets/db_admin_password >/dev/null
fi
exec /usr/lib/postgresql/16/bin/postgres -D "$D" -p 6543 -c listen_addresses=127.0.0.1 \\
  -c unix_socket_directories= -c shared_memory_type=mmap -c dynamic_shared_memory_type=mmap
"""

PG_ANCHOR = """#!/bin/sh
# The database service of the native snapshot's grant-tier run (melt/crates/melt-cli/tests/native_snapshot_real.rs).
# It answers the service's tcp health check on 6543 and holds no data: initdb into the job's own /tmp with local
# trust, no volume and no secret. The snapshot's data is testpg's, reached only through the admin role's CCSD brokers.
set -eu
D=/tmp/pg
/usr/lib/postgresql/16/bin/initdb -D "$D" -U melt --auth=trust --no-sync >/dev/null
exec /usr/lib/postgresql/16/bin/postgres -D "$D" -p 6543 -c listen_addresses=127.0.0.1 \\
  -c unix_socket_directories= -c shared_memory_type=mmap -c dynamic_shared_memory_type=mmap -c fsync=off
"""

APP = """#!/bin/sh
# The typical app, as small as the profile needs. seed: reach postgres through the relay, then exit 0.
# serve: answer /healthz on 8080. worker: wait for work (the scheduler starts it).
set -eu
case "${1:-}" in
  seed)
    i=0
    until nc -z 127.0.0.1 %(pg)d; do
      i=$((i + 1)); [ "$i" -lt 60 ] || { echo "seed: postgres unreachable" >&2; exit 1; }
      sleep 1
    done
    test -s /run/secrets/db_admin_password
    echo "seed: postgres reachable at $DATABASE_HOST as $DATABASE_USER"
    ;;
  serve)
    test -s /run/secrets/db_password && test -s /run/secrets/session_key
    exec httpd -f -p 127.0.0.1:%(api)d -h /www
    ;;
  worker)
    exec sleep 2147483647
    ;;
  *) echo "usage: /app seed|serve|worker" >&2; exit 2 ;;
esac
""" % {"pg": PG_EGRESS_PORT, "api": API_JOB_PORT}


def die(msg):
    sys.stderr.write("native_real_env: %s\n" % msg)
    sys.exit(1)


def run(*cmd, **kw):
    return subprocess.run(cmd, check=True, **kw)


# ---- images --------------------------------------------------------------------------------------------------


def exported(ref):
    """The flat file system of the pinned image, as `docker export` writes it."""
    # A digest names the same bytes wherever they came from, so a pinned image already in docker is not pulled.
    if subprocess.run(["docker", "image", "inspect", ref], capture_output=True).returncode != 0:
        run("docker", "pull", "-q", ref, stdout=subprocess.DEVNULL)
    cid = subprocess.run(["docker", "create", ref, "true"], check=True, capture_output=True, text=True)
    cid = cid.stdout.strip()
    try:
        out = subprocess.run(["docker", "export", cid], check=True, capture_output=True)
        return out.stdout
    finally:
        subprocess.run(["docker", "rm", cid], capture_output=True)


def overlay(kind):
    """The files this script adds to an image, by path: (mode, bytes) or None for a directory."""
    uid, gid = os.getuid(), os.getgid()
    files = {
        "proc": None,
        "dev": None,
        "tmp": None,
        "run": None,
        "run/secrets": None,
        "etc/hosts": (0o644, b"127.0.0.1 localhost postgres queue-api api api.internal\n"),
    }
    for s in SECRETS:
        # A delivered file is bound over a plain file the pinned tree already holds.
        files["run/secrets/" + s] = (0o644, b"")
    if kind == "postgres":
        files["usr/local/bin/melt-pg-start"] = (0o755, PG_START.encode())
        files["usr/local/bin/melt-pg-anchor"] = (0o755, PG_ANCHOR.encode())
        files["var/lib/postgresql/data"] = None
        # The native snapshot's tool jobs run from this image (melt-native-snapshot-grant-tier-run): the snapshot
        # volume is mounted at /run/snapshot and the broker volume read-only at /run/pg-brokers, and a bind needs
        # its mount point in the image.
        files["run/snapshot"] = None
        files["run/pg-brokers"] = None
    else:
        files["app"] = (0o755, APP.encode())
        files["www"] = None
        files["www/healthz"] = (0o644, b"ok\n")
    return files, (uid, gid)


def relative_link(name, target):
    """The symlink target the layer cache accepts: relative, every `..` first, never above the tree. The
    same file it named in the image. None for a link to its own directory or the root, which it refuses."""
    here = "/" + posixpath.dirname(name)
    absolute = posixpath.normpath(target if target.startswith("/") else posixpath.join(here, target))
    rel = posixpath.relpath(absolute, here)
    if rel == "." or absolute == "/":
        return None
    return rel


def flatten(raw, kind):
    """A deterministic single-layer tar of `raw` (a docker export) with this script's overlay."""
    add, (uid, gid) = overlay(kind)
    src = tarfile.open(fileobj=io.BytesIO(raw), mode="r:")
    entries = {}
    for m in src.getmembers():
        name = m.name.lstrip("./").rstrip("/")
        if not name or name == ".dockerenv":
            continue
        if not (m.isreg() or m.isdir() or m.issym() or m.islnk()):
            continue  # device nodes and fifos: the layer cache refuses them, and fastenv-ns makes /dev
        data = src.extractfile(m).read() if m.isreg() else None
        entries[name] = (m, data)
    passwd = entries.get("etc/passwd", (None, b""))[1] or b""
    group = entries.get("etc/group", (None, b""))[1] or b""
    passwd += b"melt:x:%d:%d:melt:/nonexistent:/bin/sh\n" % (uid, gid)
    group += b"melt:x:%d:\n" % gid
    add["etc/passwd"] = (0o644, passwd)
    add["etc/group"] = (0o644, group)
    for name, spec in add.items():
        m = tarfile.TarInfo(name)
        if spec is None:
            m.type, m.mode, data = tarfile.DIRTYPE, 0o755, None
        else:
            m.type, m.mode, data = tarfile.REGTYPE, spec[0], spec[1]
        entries[name] = (m, data)
    # Every parent is a directory entry, so the cache never has to imply one.
    for name in list(entries):
        parts = name.split("/")
        for i in range(1, len(parts)):
            p = "/".join(parts[:i])
            if p not in entries:
                d = tarfile.TarInfo(p)
                d.type, d.mode = tarfile.DIRTYPE, 0o755
                entries[p] = (d, None)
    out = io.BytesIO()
    dst = tarfile.open(fileobj=out, mode="w:", format=tarfile.PAX_FORMAT)
    regular = set()
    links = []
    for name in sorted(entries):
        m, data = entries[name]
        if m.islnk():
            links.append(name)
            continue
        t = tarfile.TarInfo(name)
        t.mode = m.mode & 0o7777
        t.uid = t.gid = 0
        t.uname = t.gname = ""
        t.mtime = 0
        if m.isdir():
            t.type = tarfile.DIRTYPE
            dst.addfile(t)
        elif m.issym():
            target = relative_link(name, m.linkname)
            if target is None:
                continue
            t.type, t.linkname = tarfile.SYMTYPE, target
            dst.addfile(t)
        else:
            t.type, t.size = tarfile.REGTYPE, len(data)
            dst.addfile(t, io.BytesIO(data))
            regular.add(name)
    for name in links:
        m, _ = entries[name]
        target = m.linkname.lstrip("./")
        if target not in regular:
            continue
        t = tarfile.TarInfo(name)
        t.type, t.linkname, t.mode, t.mtime = tarfile.LNKTYPE, target, m.mode & 0o7777, 0
        dst.addfile(t)
    dst.close()
    return out.getvalue()


def build_images(out):
    blobs = os.path.join(out, "blobs")
    os.makedirs(blobs, exist_ok=True)
    digests = {}
    for kind, ref in PINNED.items():
        layer = flatten(exported(ref), kind)
        hexd = hashlib.sha256(layer).hexdigest()
        path = os.path.join(blobs, hexd)
        if not os.path.exists(path):
            with open(path + ".part", "wb") as f:
                f.write(layer)
            os.chmod(path + ".part", 0o444)
            os.rename(path + ".part", path)
        digests[kind] = "sha256:" + hexd
    return digests


# ---- secrets, volumes, pki -----------------------------------------------------------------------------------


def write_secrets(out):
    d = os.path.join(out, "secrets")
    os.makedirs(d, mode=0o700, exist_ok=True)
    for s in SECRETS:
        p = os.path.join(d, s)
        if os.path.exists(p):
            continue
        fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o400)
        os.write(fd, secrets.token_hex(24).encode())
        os.close(fd)
    return d


def reset_volumes(out):
    d = os.path.join(out, "volumes")
    if os.path.exists(d):
        subprocess.run(["chmod", "-R", "u+w", d], check=True)
        subprocess.run(["rm", "-rf", d], check=True)
    os.makedirs(os.path.join(d, "data", "pgdata"), mode=0o700)
    os.makedirs(os.path.join(d, "data", LEASE_VOLUME), mode=0o700)
    os.chmod(os.path.join(d, "data"), 0o700)
    state = {
        "version": 1,
        "volumes": {
            "pgdata": {
                "id": "pgdata",
                "owner": DEPLOY_PRINCIPAL,
                "scope": "typical/postgres",
                "byte_budget": 2 << 30,
                "inode_budget": 100000,
                "retain": "retain",
                "shared_readonly": False,
                "generation": 0,
                "attachments": [],
            },
            # The scaled worker's lease sockets (feature melt-deploy-replica-lease-socket-on-provider-volume).
            # Each replica is its own service scope, so only a shared read-only volume reaches them all.
            LEASE_VOLUME: {
                "id": LEASE_VOLUME,
                "owner": DEPLOY_PRINCIPAL,
                "scope": "typical/worker",
                "byte_budget": 1 << 20,
                "inode_budget": 1000,
                "retain": "retain",
                "shared_readonly": True,
                "generation": 0,
                "attachments": [],
            },
        },
    }
    with open(os.path.join(d, "volumes.json"), "w") as f:
        json.dump(state, f)
    init_pgdata(out, os.path.join(d, "data", "pgdata"))
    return d


def init_pgdata(out, pgdata):
    """Run initdb into the pgdata volume on the host, as the invoking uid, with the pinned postgres image.

    Why: the server measures a service's readiness once, at activate, and every probe spends one of the health
    endpoint's setup-time pairs (`relay::open_probe`, `slots-exhausted`). A cold initdb takes seconds, longer
    than the pairs last at one probe per 50 ms, so Postgres on an empty volume never reads ready. The start
    script still runs initdb itself on an empty volume; this only makes the first start a warm one.
    """
    uid, gid = os.getuid(), os.getgid()
    ident = os.path.join(out, "initdb-passwd")
    with open(ident, "w") as f:
        f.write("melt:x:%d:%d:melt:/nonexistent:/bin/sh\n" % (uid, gid))
    secret = os.path.join(out, "secrets", "db_admin_password")
    run("docker", "run", "--rm", "--network", "none", "--user", "%d:%d" % (uid, gid),
        "-v", "%s:/etc/passwd:ro" % ident, "-v", "%s:/d" % pgdata, "-v", "%s:/pw:ro" % secret,
        PINNED["postgres"], "/usr/lib/postgresql/16/bin/initdb", "-D", "/d", "-U", "app_admin",
        "--auth=scram-sha-256", "--pwfile=/pw", stdout=subprocess.DEVNULL)


def openssl(cwd, *args):
    run("openssl", *args, cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def write_pki(out):
    d = os.path.join(out, "pki")
    if os.path.exists(os.path.join(d, "ctl.pem")):
        return d
    os.makedirs(d, mode=0o700, exist_ok=True)
    ec = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    openssl(d, "req", "-x509", *ec, "-keyout", "ca.key", "-out", "ca.pem", "-days", "30",
            "-subj", "/CN=melt-native-real-ca", "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign")
    with open(os.path.join(d, "ext.cnf"), "w") as f:
        f.write("subjectAltName=DNS:api.internal,IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n")
    for name in ["api", "ctl"]:
        openssl(d, "req", *ec, "-keyout", name + ".key", "-out", name + ".csr", "-subj", "/CN=" + name)
        openssl(d, "x509", "-req", "-in", name + ".csr", "-CA", "ca.pem", "-CAkey", "ca.key",
                "-CAcreateserial", "-out", name + ".pem", "-days", "30", "-extfile", "ext.cnf")
    return d


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


# ---- the spec and the integrations ----------------------------------------------------------------------------


def write_spec(out, fixture, digests, secret_dir, pki):
    text = open(fixture).read()
    root = "@ROOT@"
    old = {
        "postgres": "registry.example/postgres:16@sha256:" + "0" * 62 + "b2",
        "app": "registry.example/app:1@sha256:" + "0" * 62 + "a1",
    }
    for kind, ref in old.items():
        if ref not in text:
            die("the fixture no longer names %s; update this script with it" % ref)
        text = text.replace(ref, "%s@%s" % (REPOSITORY[kind], digests[kind]))
    subs = [
        ('socket: "@ROOT@/fastenv.sock"', 'socket: "@FASTENV_SOCKET@"'),
        ('token_file: "@ROOT@/fastenv.token"', 'token_file: "@FASTENV_TOKEN@"'),
        ('address: "127.0.0.1:7443"', 'address: "@QUEUE_ADDR@"'),
        ('ca_file: "@ROOT@/ca.pem"', 'ca_file: "%s/ca.pem"' % pki),
        ('cert_file: "@ROOT@/ctl.pem"', 'cert_file: "%s/ctl.pem"' % pki),
        ('key_file: "@ROOT@/ctl.key"', 'key_file: "%s/ctl.key"' % pki),
        # The worker CA the scheduler signs each scaled replica's certificate with (`ca_file` above already
        # mapped `worker_ca_file`, which names the same CA).
        ('worker_ca_key_file: "@ROOT@/ca.key"', 'worker_ca_key_file: "%s/ca.key"' % pki),
        ('"@ROOT@/secrets/', '"%s/' % secret_dir),
        ('root: "@ROOT@/melt"', 'root: "%s/melt"' % out),
        # The lease volume's data directory, which reset_volumes registers: fastenv's <volumes.dir>/data/<id>.
        ('volume_dir: "@ROOT@/lease"', 'volume_dir: "%s/volumes/data/%s"' % (out, LEASE_VOLUME)),
        # Postgres starts through the image's start script, which runs initdb on an empty volume.
        ("entrypoint: [/usr/local/bin/postgres, -p, \"6543\", -D, /var/lib/postgresql/data]",
         "entrypoint: [/usr/local/bin/melt-pg-start]\n    ingress: [pg]"),
    ]
    for a, b in subs:
        if a not in text:
            die("the fixture no longer holds %r; update this script with it" % a)
        text = text.replace(a, b)
    text = "\n".join(l for l in text.splitlines() if not l.startswith("# @ROOT@")) + "\n"
    if root in text:
        die("a fixture path under @ROOT@ is not mapped: %s" % [l for l in text.splitlines() if root in l])
    head = "# Generated by melt/scripts/native_real_env.py from tests/fixtures/native/typical-app.yaml. Not committed.\n"
    path = os.path.join(out, "typical.yaml")
    with open(path, "w") as f:
        f.write(head + text)
    return path


def endpoint(name, cls, to, listen=None, paths=None, slots=None):
    # A job's relay holds at most 64 slots across every endpoint it is granted, readiness endpoints
    # included (`relay::MAX_SLOTS_PER_GRANT`). The api holds four endpoints: 8 + 8 + 8 + 40 fits.
    d = {"name": name, "class": cls, "to": to, "slots": slots or SLOTS, "max_buffer_bytes": BUFFER}
    if listen is not None:
        d["listen_port"] = listen
    if paths:
        d["health_paths"] = paths
    return d


def write_integrations(out, pg_in, api_in, queue_tcp):
    relay = [
        # The seed job reaches postgres: its own loopback 5432, through the host, into postgres's ingress.
        endpoint("postgres", "database", {"kind": "addr", "addr": "127.0.0.1", "port": pg_in}, PG_EGRESS_PORT),
        endpoint("pg", "ingress", {"kind": "job_port", "port": PG_JOB_PORT}, pg_in),
        endpoint("api", "ingress", {"kind": "job_port", "port": API_JOB_PORT}, api_in),
        # The queue API speaks QUIC, which this relay does not carry; the endpoint is declared so the worker's
        # egress maps, and it reaches a TCP port nothing serves.
        endpoint("queue-api", "queue", {"kind": "addr", "addr": "127.0.0.1", "port": queue_tcp}, QUEUE_EGRESS_PORT),
        # A readiness probe spends one pair, and the server probes every 50 ms until the job accepts, so the
        # postgres health endpoint takes what the 64-slot grant bound leaves (the api job holds all four).
        endpoint("pg-health", "health", {"kind": "job_port", "port": PG_JOB_PORT}, paths=["/"], slots=40),
        endpoint("api-health", "health", {"kind": "job_port", "port": API_JOB_PORT},
                 paths=["/healthz", "/__melt_rollback_defeat__"]),
    ]
    repos = sorted(REPOSITORY.values())
    integ = {
        "images": {
            "cache_dir": os.path.join(out, "cache"),
            "registry_socket": os.path.join(out, "registry.sock"),
            "policy_revision": POLICY_REVISION,
            "principals": {DEPLOY_PRINCIPAL: repos},
            "max_bytes": 4 << 30,
            "max_files": 200000,
            "max_secs": 600,
        },
        "volumes": {"dir": os.path.join(out, "volumes")},
        "worker_max": {"worker": 2},
        "relay": relay,
    }
    evidence = profile_evidence(out)
    if evidence is not None:
        integ["profile_evidence"] = evidence
    path = os.path.join(out, "integrations.json")
    with open(path, "w") as f:
        json.dump(integ, f, indent=2)
    return path


def profile_evidence(out):
    """The recorded `native-service` run under OUT/evidence, as `crates/fastenv/tests/native_service_profile.rs`
    writes it when FASTENV_PROFILE_EVIDENCE_DIR names that directory. Without it the server advertises only
    `native-worker`, and preflight refuses the typical profile's `native-service` workloads."""
    d = os.path.join(out, "evidence")
    found = sorted(f for f in (os.listdir(d) if os.path.isdir(d) else []) if f.endswith("-native-service.native.json"))
    if not found:
        sys.stderr.write("native_real_env: no recorded native-service run under %s; the server will advertise "
                         "native-worker only (native-real-env.sh run records one first)\n" % d)
        return None
    return os.path.join(d, found[-1])


def build(out, fixture):
    out = os.path.abspath(out)
    os.makedirs(out, mode=0o700, exist_ok=True)
    if len(os.path.join(out, "registry.sock")) > 100:
        die("%s is too long for a unix socket path; name a shorter OUT" % out)
    digests = build_images(out)
    secret_dir = write_secrets(out)
    reset_volumes(out)
    pki = write_pki(out)
    spec = write_spec(out, fixture, digests, secret_dir, pki)
    integ = write_integrations(out, free_port(), free_port(), free_port())
    print("MELT_NATIVE_REAL_SPEC=%s" % spec)
    print("MELT_NATIVE_REAL_INTEGRATIONS=%s" % integ)
    print("MELT_NATIVE_REAL_QUEUE_PKI=%s" % pki)
    # The image the native snapshot's grant-tier run deploys its database service and tool jobs from.
    print("MELT_NATIVE_REAL_PG_IMAGE=%s@%s" % (REPOSITORY["postgres"], digests["postgres"]))
    for k, v in sorted(digests.items()):
        print("image %s: %s@%s (from %s)" % (k, REPOSITORY[k], v, PINNED[k]))


# ---- the registry stand-in ----------------------------------------------------------------------------------


def read_exact(conn, n):
    b = b""
    while len(b) < n:
        c = conn.recv(n - len(b))
        if not c:
            raise EOFError
        b += c
    return b


def reply(conn, obj, fd=None):
    payload = json.dumps(obj).encode()
    frame = struct.pack(">I", len(payload)) + payload
    anc = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [fd]))] if fd is not None else []
    sent = conn.sendmsg([frame], anc)
    if sent < len(frame):
        conn.sendall(frame[sent:])


def answer(conn, blobs):
    n = struct.unpack(">I", read_exact(conn, 4))[0]
    if n > 16 << 20:
        return
    req = json.loads(read_exact(conn, n))
    cred = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
    _, uid, _ = struct.unpack("3i", cred)
    principal = "uid:%d" % uid

    def refused(reason):
        reply(conn, {"descriptor": "refused", "reason": reason})

    def error(msg):
        reply(conn, {"descriptor": "error", "error_kind": "protocol", "message": msg})

    if req.get("protocol") != 1:
        return error("unsupported protocol")
    if req.get("kind") != "registry_describe":
        return error("unknown kind")
    if req.get("descriptor_kind") != "blob":
        return error("unknown descriptor kind")
    if req.get("defeat_bypass_reachability") or req.get("defeat_trust_caller_principal"):
        return refused("defeat-refused")
    grant = req.get("grant") or {}
    if req.get("caller_principal") not in (None, principal) or grant.get("principal") not in (None, principal):
        return refused("principal-mismatch")
    if time.time() >= grant.get("expires_at", 0):
        return refused("grant-expired")
    if req.get("policy_revision") != POLICY_REVISION:
        return refused("stale-policy-revision")
    repo = req.get("repository")
    if repo not in grant.get("repositories", []) or repo not in REPOSITORY.values():
        return refused("repository-not-granted")
    digest = req.get("digest", "")
    hexd = digest[len("sha256:"):] if digest.startswith("sha256:") else ""
    if len(hexd) != 64 or any(c not in "0123456789abcdef" for c in hexd):
        return refused("malformed-digest")
    if req.get("warm_root") is not None:
        return refused("unauthorized-warm-root")
    path = os.path.join(blobs, hexd)
    try:
        fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC)
    except OSError:
        return refused("not-found")
    try:
        h = hashlib.sha256()
        size = 0
        with os.fdopen(os.dup(fd), "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
                size += len(chunk)
        if h.hexdigest() != hexd:
            return refused("corrupt")
        os.lseek(fd, 0, os.SEEK_SET)
        reply(conn, {
            "descriptor": "described",
            "repository": repo,
            "kind": "blob",
            "digest": digest,
            "media_type": "application/vnd.oci.image.layer.v1.tar",
            "size": size,
            "policy_revision": POLICY_REVISION,
            "grant_id": grant.get("id", ""),
        }, fd)
    finally:
        os.close(fd)


def serve_registry(out):
    out = os.path.abspath(out)
    blobs = os.path.join(out, "blobs")
    sock = os.path.join(out, "registry.sock")
    try:
        os.unlink(sock)
    except FileNotFoundError:
        pass
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    old = os.umask(0o077)
    s.bind(sock)
    os.umask(old)
    s.listen(16)
    sys.stdout.write("registry stand-in on %s\n" % sock)
    sys.stdout.flush()
    while True:
        conn, _ = s.accept()
        try:
            conn.settimeout(60)
            answer(conn, blobs)
        except Exception as e:  # one bad caller never stops the registry
            sys.stderr.write("registry stand-in: %s\n" % e)
        finally:
            conn.close()


def main():
    if len(sys.argv) < 3:
        die("usage: native_real_env.py build OUT FIXTURE | reset-volumes OUT | serve-registry OUT")
    cmd, out = sys.argv[1], sys.argv[2]
    if os.getuid() == 0:
        die("run as an ordinary user: the throwaway server refuses host root")
    if cmd == "build":
        build(out, sys.argv[3])
    elif cmd == "reset-volumes":
        reset_volumes(os.path.abspath(out))
    elif cmd == "serve-registry":
        serve_registry(out)
    else:
        die("unknown command %s" % cmd)


if __name__ == "__main__":
    main()

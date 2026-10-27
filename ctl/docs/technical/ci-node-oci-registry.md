# Node OCI registry: digest-pinned images hosted by flowd

Status: built, 2026-10-18 (`ci-node-oci-registry`), from the design in
`ci-node-oci-registry-design`. Two parts of the design are follow-ups, named
where they appear: `forgectl registry sync` (`oci-registry-sync-command`)
and the docker_api prefetch through the registry
(`docker-api-images-from-node-registry`).

flowd optionally hosts one OCI registry per node. One store and one
verifier serve three kinds of client: CI jobs with no egress, the node's
docker daemons, and FastEnv. CI with no egress is the case that forced the
design, so it is stated first, but nothing here is CI-only.

## The problem

A `docker_api` CI job runs on a per-run internal network with no egress
(`ci-docker-proxy.md`, "Network reach of the job itself"). Some tests fetch
OCI images themselves, not through docker. The monorepo's melt `testpg` pulls
`postgres:16` and `testmail` pulls Greenmail into melt's own launcher store
(`melt/crates/melt-runtime/src/plain.rs`), which starts empty every run. With
no egress those pulls fail, so no monorepo feature can pass `run-ci`, and the
fix itself cannot pass the gate either.

The docker_api lane's image allowlist does not cover this. flowd pulls
allowlisted images into the node's docker daemon before the job starts, and
the job uses them through the docker API proxy. melt is not a docker client:
it speaks the OCI distribution protocol to a registry.

## Requirements

From the monorepo owner (2026-10-18), restated:

1. A job with no egress fetches OCI images by digest from a registry on the
   node.
2. Every manifest and blob is verified against its digest. A tampered one is
   refused, and the job fails.
3. No root and no admin setup on the node.
4. Images are not baked into the CI image, prefetched into the job, or kept
   in the job as a substitute for the registry.
5. FastEnv fetches from the same registry later.

Added here, from the operator (2026-10-18):

6. flowd is the registry's *optional* host. A node without it loses
   nothing it has today.
7. docker can pull from it too, so the node's images come from one place.

And: the registry opens no egress. A job reaches the registry and nothing
else that it could not reach before.

## Decisions

### Optional, and off by default

The registry exists only when flowd's node config has an `oci_registry:`
section. Without one nothing listens, no run gets a registry container, and
a project that lists `ci.oci_registry.images` is refused before its job
starts: `this node hosts no OCI registry (oci_registry: is not in flowd's
config)`. Turning it on is a config edit by the node's owner and a flowd
restart, nothing else.

### What it is

A pull-only, digest-only OCI distribution server, `forge-oci-serve`, built
by this workspace. It answers these endpoints and nothing else:

- `GET /v2/`
- `GET`/`HEAD /v2/<name>/manifests/sha256:<digest>`
- `GET`/`HEAD /v2/<name>/blobs/sha256:<digest>`

`<name>` is the image's upstream repository path, so a client keeps the
reference it already has and swaps only the host: `postgres:16` pinned at
`docker.io/library/postgres@sha256:ca0b...` is served at
`/v2/library/postgres/manifests/sha256:ca0b...`. A digest is served only
under the repository whose pin reached it (the pinned manifest, an index's
child manifests, and their blobs); asked for under any other name, it is
`404`. A manifest by tag gets `404` with the body `pull by digest`. Every
write method gets `405`. There is no catalog, no tag list and no auth,
because there is nothing to protect but content that is already pinned.

A pinned digest may be a multi-arch index, as both of the monorepo's pins
are. The registry serves the index unchanged, plus the child manifest for
each platform it holds and that manifest's blobs. A child the store does not
hold is `404`, so a client on another platform fails by name rather than
getting the wrong image.

### Where the content lives

A content-addressed store owned by flowd's uid, under flowd's cache root:
`<cache_root>/oci/blobs/sha256/<digest>`, the OCI image-layout shape. Manifests
and blobs are both blobs. No root: the store is a directory flowd already
owns.

### How images first get in

Node config names them, in the shape the docker_api allowlist already uses:

```yaml
oci_registry:
  images:
    postgres:16: docker.io/library/postgres@sha256:<64 hex>
    greenmail/standalone:2.1: docker.io/greenmail/standalone@sha256:<64 hex>
```

- A value must be pinned by digest. A tag is refused at config load, by
  name, as `docker_api.images` already does.
- flowd fills the store from the host, which has egress, after it loads the
  config: it fetches each manifest by its pinned digest. For an index it
  fetches the child manifest for the node's own platform (`linux/amd64`
  here) and, for each manifest, every blob it names. It verifies each
  against its digest before the file moves into the store. A fetch that fails leaves nothing in the store
  and is reported at startup and in `peer-status`.
- The fill runs on a thread of its own, after the host listener is bound
  and without holding flowd's socket closed (`oci-fill-off-the-startup-path`:
  a first start with two monorepo pins once took 37.8 s). flowd's log gets
  one `oci registry:` line per pin as its fill ends. Until a pin is held in
  full, every endpoint answers `404` for it, and a run whose
  `ci.oci_registry.images` names it is refused by name (`the node registry
  has not stocked <name> yet`) rather than served a partial image.
- `forgectl registry sync` asks flowd to fill every pin its config names
  now, on the request's own thread, and prints one line per pin. A pin added
  to `oci_registry.images` is served by the host listener and named by new
  runs once its line reads `fetched` or `already held`, with no restart.
  Adding the first `oci_registry:` section still needs one restart, since
  the listener is bound at startup.
- The committed `.forgectl.yaml` may list the images a project needs
  (`ci.oci_registry.images: [...]`), so a missing one is refused before the
  job starts, by name. It cannot add an image the node lacks, the same rule
  as `ci.docker_api.images`.

So content enters only by an operator's pinned digest, on the host, verified
on the way in. A job can never add, replace or delete anything.

### Who reaches it, and how

| Client | Where it runs | Endpoint |
|---|---|---|
| A CI job with no egress | an isolated per-run network | a per-run registry container: `http://forge-registry:5000` |
| docker on the node, and flowd's own docker_api image prefetch | the host | flowd's loopback listener: `127.0.0.1:<port>` |
| FastEnv | the host | the same loopback listener |
| ctl's nested dockerd in CI | a granted egress network | a follow-up (see "How it fits") |

Every endpoint is the same server code over the same store, read-only.

### The host listener: docker and FastEnv

flowd serves the registry on `127.0.0.1:<port>` (`oci_registry.listen`,
default `127.0.0.1:5005`), loopback only, never a routable address.

- docker treats a registry on `127.0.0.0/8` as allowed over plain HTTP with
  no `insecure-registries` entry, so the node's docker pulls with no daemon
  config: `docker pull 127.0.0.1:5005/library/postgres@sha256:<index>`.
  docker pulls the index, then the platform manifest, then the blobs, all by
  digest, which is all this server answers. It must send the headers docker
  checks: `Content-Type` of the stored media type and
  `Docker-Content-Digest`.
- flowd's docker_api allowlist images come from this listener too, so a CI
  run needs no egress to Docker Hub even on the host side
  (`docker-api-images-from-node-registry`, `docker_api/supply.rs`). A digest
  the daemon lacks is pulled from here under the listener's repository name,
  `127.0.0.1:<port>/<repository>@<digest>`, and the proxy rewrites the job's
  reference to that name.
- FastEnv uses the same listener, with any OCI client.

Any local user can read from the listener. That is acceptable because it
serves only images the node owner pinned, and it accepts no write.

### How a job with no egress reaches it

The run network's isolated gateway gives the host no address on the bridge,
so a job cannot reach the host listener, by design. flowd starts one
registry container per `docker_api` run instead, attached only to that
run's internal network, next to the proxy it already starts:

- Image: a pinned base image with `forge-oci-serve` mounted read-only, the
  way the rustc cache wrapper is mounted (`universal-isolation.md`). The
  binary is static, so the base image's libc does not matter.
- The store is mounted read-only. The container runs as `65534:65534`, with
  `--read-only`, `--cap-drop=ALL` and `no-new-privileges`.
- It is a run object: stamped with the run label, removed at teardown, swept
  at startup reconcile, exactly like the run network.
- The job gets `FORGE_OCI_REGISTRY=http://forge-registry:5000` and the
  network alias `forge-registry`. That variable is the endpoint the monorepo
  points `testpg` and `testmail` at.

The run network stays internal with the isolated gateway
(`run_network::verify_isolated`). The registry container has no other
network, so it is not a route out. The job gains exactly one reachable
address, and that address serves only bytes already pinned on the node.

Plain HTTP on that network is deliberate. TLS would protect the transport
from a party that does not exist on an isolated per-run bridge, while the
digests already protect the content end to end.

### Digest verification

Verification happens twice, and either is enough to refuse:

- `forge-oci-serve` hashes the whole blob before it sends a header. On a
  mismatch it answers `500` with no body and logs
  `refused: content does not match sha256:<digest>`. Reading a blob twice
  costs disk time only, on a store that sees a few hundred megabytes per run.
- The client checks digests too. OCI clients verify a blob against the
  digest they asked for, and melt does. The defeat runs below prove the
  server half alone, so a client that skips the check is still protected.

## How it fits the neighbouring work

- `docker-proxy-granted-egress-via-flowd-proxy`: that feature closes the
  route from a *granted* network's children to host ports. The registry adds
  no granted network and no gateway. It sits on the internal, isolated run
  network only, so it neither depends on that fix nor reopens what it
  closes.
- `no-root-assumptions`: nothing here runs as root or needs a root-owned
  path. The store is flowd-owned under its cache root, the container runs as
  65534, and the host listener binds an unprivileged loopback port.
- ctl's own CI: ctl's tests pull `alpine:3` through the nested dockerd of the
  `nested_containers` lane, which is why the node grants ctl's CI egress to
  Docker Hub today (2026-10-18). A per-run registry container on that
  lane's network, given to the nested dockerd as `--registry-mirror`, would
  let that grant go. It is a follow-up, not part of `ci-node-oci-registry`.
  Since `ci-skipped-tests-run-in-ci` (2026-10-19) the images the container
  tests inspect for by name (`ci/images.tsv`) no longer come that way: the
  CI image bakes them as a forge-oci store, verified by digest at build, and
  `ci/stock-images.sh` serves that store with `forge-oci-serve` on the run's
  loopback so the nested dockerd pulls them by digest. The test that fills a
  registry from Docker Hub (`a_docker_api_job_runs_an_image_only_the_node_registry_supplies`)
  still needs the grant.

## Authorized local descriptors (`ctl-registry-authorized-descriptors`, 2026-10-25; wire transport `ctl-registry-descriptor-transport`, 2026-10-27)

Status: the library API is built in `forge-oci` (`crates/oci/src/descriptor.rs`),
and the bounded local transport is built in `flowd` (`crates/flowd/src/oci_registry.rs`),
`forge-flowd-client` (`crates/flowd-client/src/descriptor.rs`), and `forge-uds`
(`crates/uds/src/lib.rs`).

A local reader gets content through `Registry::describe(grant, request, now)`
or over the flowd Unix domain socket via `describe_descriptor(...)`.
The request names a repository, a kind (manifest or blob), a digest as text,
the policy revision the caller was authorized under, and optionally a
warm-cache root. An allowed request returns a `Descriptor`: the repository,
digest, media type, size, policy revision, grant id, and an open file descriptor whose
content was hashed through that same handle. No path under `blobs/sha256/`
leaves the API or socket transport, and a request cannot name one.

- **One decision.** The HTTP server and `describe` both call `Access::reachable`
  under one lock and one policy revision. A test compares both paths over the
  same pins and malformed digests and requires equal allow and deny.
- **Wire transport and descriptor passing.** Requests flow over flowd's bounded
  Unix domain socket (`kind: "registry_describe"`). Descriptor passing uses
  `libc::sendmsg` and `libc::recvmsg` with `SCM_RIGHTS` ancillary control
  messages and `MSG_CMSG_CLOEXEC` to prevent handle leakage across child
  processes. The opened file descriptor is transferred directly to the client.
- **Peer authentication and principal binding.** flowd inspects peer credentials
  via `SO_PEERCRED` on the connecting Unix socket, extracting the caller's real
  UID (`uid:<peer_uid>`). The caller cannot forge or spoof its principal. When a
  grant specifies a principal, it must match the authenticated peer UID or be
  refused with `principal-mismatch`.
- **Integrity and binding.** Principal, grant ID, policy revision, repository,
  and content integrity are bound together. The descriptor's content is verified
  against the requested digest before file descriptors are transferred.
- **Every check runs on every call**, in this order: `grant-revoked`,
  `grant-expired`, `authority-unavailable`, `stale-policy-revision`,
  `principal-mismatch`, `repository-not-granted`, `malformed-digest`,
  `unauthorized-warm-root`, `not-found`, `corrupt`. Unreachable and absent are
  one answer, `not-found`, as HTTP answers `404` for both.
- **Revision.** It rises on `set_access`, `revoke_grant` and a change of authority
  availability. A request made under an older revision is refused, so a cached
  grant cannot outlive a pin change. The caller re-reads the revision.
- **Revocation.** `revoke_grant` takes effect on the next call and wins offline.
  It is held in memory. Persisting it across a restart belongs to the grant
  host (`fastenv-socket-grant`, `fastenv-runtime-journal-recovery`).
- **Offline.** When the grant authority is unreachable, a grant works only while
  its explicit `offline_until` has not passed. An unreachable authorizer is
  never permission. A cache hit gets no exception.
- **Warm roots.** A named root must be absolute, free of `.` and `..`, free of
  symlinks, and listed on the grant exactly. A subdirectory of a listed root
  is not listed.
- **Grants.** `Grant` is a verified value. Signed job-token verification is the
  grant host's job, per the owner decision of 25 October 2026. A grant scopes
  repositories only. A per-digest grant is not built, so the digest grants of
  `docs/technical/runtime-architecture/04-fastenv-service.md` are narrowed by
  repository plus reachability, nothing finer.

Defeat runs:
1. `defeat_run_bypassing_reachability_allows_observing_foreign_digest`
   removes the repository reachability check. A foreign digest in the store becomes
   observable in controlled negative testing.
2. `defeat_run_trusting_caller_supplied_principal_allows_observing_foreign_cached_digest`
   bypasses peer credential authentication and trusts a caller-supplied principal. A
   foreign cached digest becomes observable in controlled negative testing.
Both demonstrate that reachability policy enforcement and kernel-authenticated peer
credentials are load-bearing controls.

## Alternatives rejected

- **Bake images into the CI image.** The owner ruled it out. It also ties
  every image bump to a CI image rebuild and its cache.
- **Prefetch into the job.** Ruled out by the owner. It also gives the job a
  writable copy it could alter before the test reads it.
- **An in-job cache.** Ruled out by the owner. It also starts empty on every
  checkout, so the first run still needs egress.
- **A pull-through proxy to Docker Hub.** It needs egress, which the lane
  exists to deny, and trusts whatever the upstream serves at fetch time.
- **Only a host listener, for every client.** The run network's isolated
  gateway gives the host no address on the bridge, by design, so a CI job
  cannot reach a host listener. Weakening that isolation would undo the
  defeat test that proves it. The host listener serves host clients only.
- **Only per-run containers, for every client.** docker and FastEnv would
  then need a container started for them, and a port or network to reach
  it. The loopback listener is simpler for clients that are already on the
  host.
- **Serve through a mounted unix socket.** It would need melt and every other
  client to speak HTTP over a unix socket. Few OCI clients do.
- **Run the standard `registry:2` image.** It accepts pushes, serves tags and
  carries a large surface. A read-only, digest-only server of a few hundred
  lines is easier to audit and to defeat-test.

## Defeat runs `ci-node-oci-registry` must pass

1. **Pull and run.** A `docker_api` job with no egress fetches a pinned
   multi-arch image by its index digest, under its upstream repository path,
   from `$FORGE_OCI_REGISTRY`, and runs it.
1a. **Wrong name.** The same digest asked for under another repository path
   is `404`.
2. **Tampered blob.** Corrupt one stored layer. The same job fails, and the
   server log names the digest. Restore it, and the job passes again.
3. **Tampered blob, client not checking.** Fetch the corrupted layer with a
   client that does not verify (`curl`). It gets `500` and no body, so the
   server half holds alone.
4. **By tag.** Request the manifest by tag. Refused with `404 pull by digest`.
5. **No egress.** From the same job, a request to any other host fails, and a
   request through the registry container to an outside host fails.
6. **No writes.** `PUT`, `POST`, `PATCH` and `DELETE` to `/v2/...` are
   refused with `405`. The store is unchanged afterwards.
7. **Not on the node.** A project that lists an image the node lacks is
   refused before the job starts, by name.
8. **Teardown.** After the run, kill or success, no registry container
   remains, and startup reconcile removes one left by a crash.
9. **docker pulls from the host listener.** `docker pull
   127.0.0.1:<port>/library/postgres@sha256:<index>` succeeds with no
   docker daemon config. The same pull by tag is refused.
10. **Loopback only.** The listener does not answer on any non-loopback
    address of the host.
11. **Off by default.** With no `oci_registry:` section, nothing listens, no
    run gets a registry container, and a project that lists
    `ci.oci_registry.images` is refused by name.

## Settled with the monorepo (2026-10-18)

- melt's launcher already fetches by digest from a plain-HTTP registry
  (`Trust::PlainHttp` in `melt-runtime/src/registry.rs`) and checks every
  byte against its digest. The monorepo's `ci-local-oci-registry` points it
  at `$FORGE_OCI_REGISTRY`, stripping the scheme for `Registry::new`, so the
  variable keeps its `http://`.
- The two pins today are multi-arch indexes,
  `library/postgres@sha256:ca0bd484cb98bf4b24eb1010e73fb3fcbd6714d240fbc1a10eea5b7dbecb641d`
  and
  `greenmail/standalone@sha256:d6db42a4fc258fec0948b1ae7b579fd06947cc92087c162ec0597972a6c36850`.
  Serving the index and the node's own platform child answers the
  multi-arch question; fetching every platform an index lists would store
  images no job on this node can run.

## As built (2026-10-18)

- `crates/oci` (`forge-oci`): the store, the access rules, the fill and
  `forge-oci-serve`. A client that opens with a TLS hello gets a plain HTTP
  `400` and a drain, because that is what makes docker fall back to HTTP for
  a loopback registry; waiting for a request line hung docker until it gave
  up.
- `crates/flowd/src/oci_registry.rs`: the `oci_registry:` config (`images`,
  `listen`, `platform`, and `server`, the static `forge-oci-serve` a run's
  container runs, defaulting to the one installed next to flowd), the fill
  at startup and the host listener.
- `crates/flowd/src/docker_api/registry_container.rs`: the per-run
  container, started after the proxy and before the job, torn down with the
  run's labels.
- `.forgectl.yaml` `ci.oci_registry.images` reaches flowd in the run's
  sandbox config and is checked before anything starts.
- `cargo release-rustc-cache` builds `forge-oci-serve` static, and
  `scripts/install-release.sh` installs it when built.

Defeat runs proven on this node: 1, 1a, 2, 3, 4, 5, 6, 8 and 11 by tests
that run in CI; 9 by `host_docker_pulls_by_digest_from_the_loopback_listener_and_not_by_tag`,
which needs egress and runs only when asked. 7 is the same check as 11 for
a node that has a registry but lacks the name. 10 holds by construction: a
non-loopback `listen` is refused at config load.

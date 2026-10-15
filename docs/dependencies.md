# External dependencies outside Cargo

Things this repository downloads or installs that `Cargo.lock` does not pin.
Each entry names the exact version, where it is pinned, and why.

| Dependency | Version | Pinned in | Verified by | Why |
|---|---|---|---|---|
| Docker Engine, static release (`docker`, `dockerd`, `containerd`, `runc`, `docker-proxy`, `docker-init`) | 28.5.2 | `ci/Dockerfile` (`DOCKER_VERSION`) | sha256 `ea90cfd12e1eeb12aa1c971741adb8bd4ed88e2a574eaac13f5029a1dbc6300d`, checked at build (`DOCKER_SHA256`) | The CI image's inner daemon. The docker API proxy refuses any daemon before docker 28, because isolated internal networks need `com.docker.network.bridge.gateway_mode_ipv4=isolated` (`docs/technical/ci-docker-proxy.md`). Debian's `docker.io` was 26.1.5. |

To move the version, change both build arguments together. Download
`https://download.docker.com/linux/static/stable/x86_64/docker-<version>.tgz`,
take its sha256, and record the new row here in the same commit.

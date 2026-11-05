# This app's CI image (melt/docs/design/consumer-ci.md, "An app's own crates"). `.forgectl.yaml` names it as
# `ci.image: 'dockerfile:ci/Dockerfile:.'`, so forgectl builds it on the host, with network, from the repository root.
# The CI job then runs in it with no network.
#
# The base is the Melt consumer CI image of this app's melt tag, pinned by digest. It caches the Melt git source at the
# tag and every crates.io crate a fresh scaffold locks. The step below adds the crates.io crates this app's own
# Cargo.lock names beyond those. crates.io is public, and the Melt git source is already in the base's cache at the
# locked commit, so the build needs no credential.
FROM __IMAGE__

# The base sets CARGO_NET_OFFLINE=true. Only this step turns it off. `cargo fetch --locked` reads the workspace
# manifests and the lockfile, fetches for every target, and refuses a lockfile that does not match the manifests. The
# copied tree is removed: forgectl bind-mounts the app's tree per run. The cache is opened to any uid, because the job
# runs as the host user's uid.
COPY Cargo.toml Cargo.lock /opt/app-fetch/
COPY crates /opt/app-fetch/crates
RUN cd /opt/app-fetch \
    && CARGO_NET_OFFLINE=false cargo fetch --locked \
    && cd / \
    && rm -rf /opt/app-fetch \
    && chmod -R a+rwX /usr/local/cargo

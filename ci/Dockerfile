FROM rust:1.98

# The sandbox runs as the invoking host user's numeric uid. Give tools a
# passwd entry through nss_wrapper instead of baking in one host's ids.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        python3 python3-yaml git curl unzip ca-certificates libnss-wrapper \
    && rm -rf /var/lib/apt/lists/* \
    && ln -s /usr/lib/x86_64-linux-gnu/libnss_wrapper.so /usr/local/lib/libnss_wrapper.so

# Bun runs prettier for the document format check. Pinned to the version the
# repository is developed against.
RUN curl -fsSL https://bun.sh/install | BUN_INSTALL=/usr/local bash -s "bun-v1.3.14"

# rust images ship rustc and cargo only. The gates need rustfmt and clippy.
# Re-open the toolchain directories so any uid can write cache entries.
RUN rustup component add rustfmt clippy \
    && chmod -R a+rwX /usr/local/cargo /usr/local/rustup

# There is deliberately no COPY of the source and no dependency fetch. The
# source arrives as a per-run bind mount, and caches are per-step mounts named
# in .forgectl.yaml.

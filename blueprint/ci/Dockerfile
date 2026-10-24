FROM python:3.12-slim

# The sandbox runs as the invoking host user's numeric uid, never root. Give tools
# a passwd entry through nss_wrapper instead of baking in one host's ids.
RUN apt-get update \
    && apt-get install -y --no-install-recommends git libnss-wrapper \
    && rm -rf /var/lib/apt/lists/* \
    && ln -s /usr/lib/x86_64-linux-gnu/libnss_wrapper.so /usr/local/lib/libnss_wrapper.so \
    && pip install --no-cache-dir 'PyYAML==6.0.2'

# The source arrives as a per-run bind mount owned by the host user. Git refuses such
# a tree as "dubious ownership" and the retired terms tests run `git archive`.
RUN git config --system --add safe.directory '*'

COPY ci/entrypoint.sh /usr/local/bin/ci-entrypoint
RUN chmod 0755 /usr/local/bin/ci-entrypoint
ENTRYPOINT ["/usr/local/bin/ci-entrypoint"]

# There is deliberately no COPY of the source and no dependency fetch beyond the lines
# above. The source arrives as a per-run bind mount.

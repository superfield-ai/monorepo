# Web host

`melt-web-host` (`crates/melt-web-host`) is the workload that serves one signed web bundle ([web-bundle.md](web-bundle.md)) and forwards `/api` to the API server. The library is `Host::start(config) -> Result<RunningHost, Refusal>`. The binary `melt-web-host` only parses flags and calls it. The consumer is carbonext-infra, whose web app's hosting contract these rules meet.

## Command

```text
melt-web-host --listen <addr> --bundle <dir> --trusted-key <file>... --env <name> --name <name> --api-upstream <http://host:port> [--previous <dir>] [--no-transform]
```

Every flag but `--previous` and `--no-transform` is required. `--trusted-key` may repeat. An unknown, repeated or missing flag exits 2. `--no-transform` takes no value, so the word after it is read as the next flag ([No transform](#no-transform)). No flag takes key bytes and no environment variable is read. A trusted key file is a PEM SubjectPublicKeyInfo P-256 public key. It is public, and the deploy side supplies it as a mounted file. The signing key stays in CCSD.

`SIGTERM` or `SIGINT` stops accepting, lets requests in flight finish for up to 10 seconds, and exits 0.

## Start

Everything is checked before the socket is bound. A refusal exits 1 with `refused: <name>` on standard error.

| Refusal | Meaning |
|---|---|
| `api upstream <value>` | the value is not `http://host:port` with no user, path or query |
| `trusted key <path> is inside a bundle` | the key file, or the entry that names it, is inside `--bundle` or `--previous`, so trust would come from the bundle |
| `trusted key <path>` | the file is not a PEM P-256 public key |
| the names of `verify` in [web-bundle.md](web-bundle.md) | the current or the previous bundle did not verify for `--env` and `--name`, with served version 0 |
| `hidden file <path>` | the current or the previous bundle's signed manifest lists a path with a segment that starts with a dot, outside `.well-known/` |
| `content type <name>` | the current or the previous bundle lists a file with no known content type ([web-bundle.md](web-bundle.md), "Content types") |
| `previous version` | the previous bundle's version is not below the current one |
| `index.html` | the current bundle does not list `index.html` |
| `csp.json` | the current bundle lists no `csp.json`, or it is not `{"script-src": [...]}` with entries of the form `'sha256-<44 base64 characters>'` |
| `listen <addr>: <error>` | the address could not be bound |

A manifest path holds no `/` today ([web-bundle.md](web-bundle.md)). A signed manifest that lists a hidden path with a `/`, such as `assets/.git/config`, is refused as `hidden file`. Any other path with a `/` is refused as `manifest`, a path under `.well-known/` included. So a bundle cannot carry `.well-known/` files yet.

On success the host writes one line to standard output with the environment, name, version, build id, key fingerprint and bound address.

## Static files

The host serves the verified bytes from memory and never reads the directory again. `GET` and `HEAD` of `/` and `/index.html` answer the current `index.html`. A path that names a current file answers it, matched byte for byte with no percent decoding. A name of the form `<stem>-<hash>.<ext>` (`melt_web_bundle::is_hashed`) gets `Cache-Control: public, max-age=31536000, immutable`. Every other name gets `no-cache`. A hashed name that only the previous release has is served from it, as immutable. `index.html` never comes from the previous release. Content types come from `melt_web_bundle::content_type` ([web-bundle.md](web-bundle.md), "Content types"). Every served file has one, because a bundle with a file that has none does not start. Anything else is 404. Any other method is 405. [`--no-transform`](#no-transform) adds one directive to these `Cache-Control` values.

Every answer the host or melt-http makes carries `X-Content-Type-Options: nosniff` and this policy, with the hashes of `csp.json`. That covers the files, `GET /healthz`, `GET /readyz`, every 404, every 405 and the 502 of an unreachable upstream. Only the upstream's answers go without them.

```text
default-src 'self'; script-src 'self' <hashes>; style-src 'self'; connect-src 'self'; img-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'self'
```

melt-http answers `GET /healthz`, `GET /readyz` and the JSON 404 for a refused path before the host sees the request. The host gives melt-http both headers for those answers (`Server::own_answer_headers`, [http.md](http.md)). A path outside `/api` that is not canonical, such as `//a`, `/a/` or `/a/../b`, is refused this way. hyper's own answer to a request it cannot parse carries neither header.

## Forwarding

`/api` and everything under `/api/`, for `GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE` and `OPTIONS`, goes to the upstream with the same method, path and query, byte for byte. A trailing slash and `//` are kept, as in `/api/items/` and `/api//items` (`Server::forward_prefix`). Other methods get 405. A path with a `.` or `..` segment, raw or `%2e`-encoded, never reaches the upstream: melt-http answers it 404, so no forwarded path climbs out of `/api`. Bodies stream in both directions. Request headers pass unchanged except `Host` and the hop-by-hop set (`Connection`, `Keep-Alive`, `Proxy-Authenticate`, `Proxy-Authorization`, `TE`, `Trailer`, `Transfer-Encoding`, `Upgrade`, and any header `Connection` names). The TCP peer is appended to `X-Forwarded-For`. melt-http's client sets `traceparent` and `x-request-id`.

The answer's status, headers and body come back unchanged, hop-by-hop headers dropped. The one exception is `Cache-Control` under [`--no-transform`](#no-transform). `Set-Cookie` stays. The host adds no policy. Without `--no-transform` it adds no cache header. melt-http's server sets its own `traceparent` and `x-request-id` on every answer, these included. When the upstream gives no answer head within 30 seconds, or cannot be reached, the host answers 502 with `{"error": "the web host could not reach the API"}`. The 30 seconds include sending the request body.

## No transform

A relay or an edge may rewrite a body on its way to the browser. A Cloudflare zone with Web Analytics adds its script to HTML answers. The bundle's policy blocks that script, and the consumer's web app then did not load. The `Cache-Control` directive `no-transform` tells such a relay to leave the body as it is. `--no-transform` (`Config::no_transform`) adds it to every answer the host sends, so no second forwarder is needed in front of the host. It is off by default.

| Answer | `Cache-Control` with `--no-transform` |
|---|---|
| `index.html` and every other name with no content hash | `no-cache, no-transform` |
| a hashed asset, of the current or the previous release | `public, max-age=31536000, immutable, no-transform` |
| `/healthz`, `/readyz`, and the 404, 405 and 502 answers of the host or melt-http | `no-transform` |
| a forwarded answer with no `Cache-Control` | `no-transform` |
| a forwarded answer whose `Cache-Control` does not name `no-transform` | one header: every upstream value in order, then `no-transform` |
| a forwarded answer whose `Cache-Control` names `no-transform`, in any case | the upstream's headers, unchanged |

The policy and `X-Content-Type-Options` do not change, and a forwarded answer still gets neither. hyper's own answer to a request it cannot parse gets no `Cache-Control`. The flag sets a header only, and the host cannot make a relay obey it. No test runs behind Cloudflare.

## Packing

Build the binary static, then pack it with the bundles as the assets ([deploy.md](deploy.md), "Building an image"). The assets directory holds `current/`, and `previous/` when there is one.

```sh
cargo build --release --locked -p melt-web-host --target x86_64-unknown-linux-gnu \
  --config "target.x86_64-unknown-linux-gnu.rustflags=['-C', 'target-feature=+crt-static']"
melt image build --binary target/x86_64-unknown-linux-gnu/release/melt-web-host --assets <assets-dir> --out <layout-dir>
```

In the image, run it with `--bundle /app/web/current`, and `--previous /app/web/previous` when present. The static glibc build resolves an upstream host name with the files and DNS lookups built into glibc 2.34 or later. A lookup in a built image has not been tested.

A new release is a new image. The running host picks up no new bundle.

## Not covered

TLS ends at the deployment's relay or edge. The host does no compression and no rate limit.

## Tests

`cargo test --locked -p melt-web-host --test serve` covers serving, headers, the previous bundle, forwarding and every start refusal on real loopback sockets. Its defeat run `defeat_without_forward_prefix_a_trailing_slash_api_path_is_404` builds the host with the debug-only `Defeat::NoForwardPrefix`. Its defeat run `defeat_with_the_octet_stream_fallback_an_untyped_bundle_starts` sets the debug-only `Defeat::SkipTypeCheck`, and the host then starts and serves `notes.txt` as `application/octet-stream`. The same test file starts the binary with and without `--no-transform` and compares exact `Cache-Control` values: `no_transform_marks_every_static_answer`, `no_transform_marks_every_own_answer`, `no_transform_merges_into_forwarded_cache_control`, `without_no_transform_answers_are_unchanged` and `no_transform_is_a_bare_flag_given_at_most_once`. `cargo test --locked -p melt-web-host --lib` covers the merge of one `Cache-Control` value. `cargo test --locked -p melt-web-host --test image` builds the static binary, packs it with `melt image build`, and runs it from the unpacked layer. It does not deploy the image. Both sign with a key made in memory, so no CCSD signature is proven here.

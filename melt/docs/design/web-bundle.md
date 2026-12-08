# Signed web bundles

A Melt app that ships a static web bundle signs it once and verifies it wherever it is served. The library is `melt-web-bundle` (`crates/melt-web-bundle`). The commands are `melt web-bundle sign` and `melt web-bundle verify`. The decisions are in [../decisions.md](../decisions.md), 2026-11-24 and 2026-11-25.

The library holds no private key and makes no CCSD call. The signing key lives in CCSD. `melt web-bundle sign` asks CCSD for the signature ([Sign through CCSD](#sign-through-ccsd)). `melt-web-host` serves a verified bundle ([web-host.md](web-host.md)).

## Layout

A bundle is one directory. It holds every dist file at its top, plus `manifest.json` and `manifest.sig`. It has no subdirectory, no link, and no other entry. The directory is the archive, so `melt image build --assets` can pack it.

## Manifest

`manifest.json` is the exact bytes that are signed: format 2 of CCSD's typed signing (plan feature `ccsd-typed-sign-release-manifest`). The two sides must agree byte for byte. The golden vector is `crates/melt-web-bundle/tests/data/release_manifest_v1.json`.

- One JSON object, UTF-8, no whitespace. Keys in this order: `schema` (the number 1), `environment`, `name`, `version`, `buildId`, `gitSha`, `files`.
- `environment` and `name` are `[a-z0-9-]{1,63}`.
- `version` is an integer from 1 to 2^53-1.
- `buildId` is `[A-Za-z0-9._-]{1,128}`.
- `gitSha` is 40 lower-case hex digits.
- `files` is an array of `{"path":P,"sha256":H,"size":N}`, sorted by `path` as bytes, with no repeated path, 1 to 1024 entries.
- `P` is `[A-Za-z0-9._-]{1,100}`, never `.`, `..`, `manifest.json` or `manifest.sig`. `H` is 64 lower-case hex digits. `N` is a non-negative integer.
- No string needs an escape, so none is written or accepted.
- The whole manifest is at most 61440 bytes.

The parser decodes, encodes again, and refuses any byte difference. There is no creation time, so two signs of the same dist and options give the same bytes.

## Signature

The signed bytes are `TYPED_SIGN_DOMAIN` (`ccsd-typed-sign-v1\0`, imported from `ccsd-protocol`), then the format byte `FORMAT_MELT_RELEASE_MANIFEST` = 2, then `manifest.json`. The signature is ES256: a 64-byte low-S `r || s`. A high-S signature is refused.

`manifest.sig` is one line ending in a newline:

```text
es256 <key fingerprint> <base64 of the 64-byte r||s>
```

The base64 is the standard alphabet with padding. The fingerprint is the first 16 hex digits of the SHA-256 of the 65-byte SEC1 public key.

## Sign

`sign(dist, out, options, signer)` reads the regular files at the top of `dist` and sorts them by name. The options are the environment, the name, the version, the build id and the git sha.

It refuses, before it calls the signer: a directory, a link or any other entry type in `dist`, a name a manifest cannot hold (which includes `manifest.json` and `manifest.sig`), a file with no known content type (`dist entry "<name>" has no known content type`), an empty dist, any option or file count outside the manifest rules, and an `out` that exists and is not an empty directory.

The signer is the `ManifestSigner` trait. Its one method takes the version and the canonical manifest bytes and returns the signature and the SEC1 public key. It receives the manifest only. Adding the domain and the format byte is its contract, as in CCSD's `KeySignTyped`. `sign` verifies the answer under the returned public key before it writes anything. A signature that does not verify writes nothing. `manifest.sig` is written last, so a bundle cut short does not verify.

## Sign through CCSD

```text
melt web-bundle sign --dist <dir> --out <dir> --env <name> --name <name> --version <n> --build-id <id> --git-sha <sha> --ccsd-socket <path> --key <signing key name>
```

Every flag is required. `--ccsd-socket` is an absolute path. `--key` is the name of a durable code-signing key (ccsd ADR 0040). An administrator makes that key with `ccsd-ctl signing-key create` or `import`, with the UID that runs `melt` as its owner. `ccsd-ctl signing-key public` writes the public key file that `verify` pins. The `ccsd` needs a `--typed-sign` file whose `release_manifest` object allows the environment and the name. No flag takes a key file or key bytes, and `melt` reads no environment variable for this command. There is no `keygen`.

The signer is `CcsdSigner` (`crates/melt-cli/src/web_bundle_ccsd.rs`), on melt-cred's `CcsdClient`. It connects only when `sign` hands it the manifest, so a release that `sign` refuses first never reaches CCSD. It reads the key ID and public key by name (`SigningKeyPublic`). Then it sends `KeySignTyped` with format 2, the version as the nonce, and the SHA-256 of the manifest as the approved digest. Each read and write of the socket has 30 seconds. `sign` verifies the answer under that public key before it writes anything.

On success the command exits 0 and prints these four lines:

```text
manifest: <out>/manifest.json
key: <key fingerprint>
version: <n>
manifest sha256: <hex>
```

The printed SHA-256 is the `detail` of CCSD's audit record for the signature (action 114).

A failure exits 1 with one line on stderr and writes no bundle. A wrong command line exits 2 and names the flag.

| Line | Meaning |
|---|---|
| `ccsd refused: unauthorized` | the caller's UID does not own the key |
| `ccsd refused: environment not allowed` | the environment is outside the policy |
| `ccsd refused: name not allowed` | the name is outside the policy |
| `ccsd refused: version already signed` | the key has signed this version or a later one |
| `ccsd refused: unknown key` | no signing key has that name |
| `ccsd socket: <error>` | the socket failed, as when no daemon listens |
| `ccsd refused: <code>`, `ccsd refused (code <n>): <reason>` or `ccsd protocol: <what>` | any other CCSD failure, in melt-cred's words |
| `refused: <reason>` | `sign` refused the dist, an option or `--out`, or could not read or write a file |

CCSD says `unknown key` only to its administrators. Any other caller that names a key it does not own, present or absent, gets `unauthorized`.

CCSD spends the version when it accepts the request. A run that fails after that, such as a full disk at `--out`, needs a higher version.

## Verify

`verify(bundle_dir, trusted_keys, environment, name, served_version)` returns the first refusal in this order:

| Refusal | Meaning |
|---|---|
| `signature malformed` | `manifest.sig` is not a regular file holding one line of the form above |
| `untrusted key <FP>` | no trusted key has that fingerprint |
| `signature does not verify (key <FP>)` | the signature does not cover `manifest.json`, or `manifest.json` is not a regular file of at most 1 MiB |
| `manifest` | the manifest is not canonical, or a field is out of range |
| `environment` | the manifest is for another environment |
| `name` | the manifest is for another name |
| `version` | the version is not above `served_version`, where nothing served is 0 |
| `files` | an entry that is not a regular file, a link, a directory, a missing file, or an extra file |
| `contents` | a size or SHA-256 differs |

Until the signature verifies, a refusal names nothing read from the bundle except the fingerprint, checked as 16 hex digits. On success `verify` returns the manifest, the fingerprint, and each file's bytes, held in memory. A server serves those bytes and never reads the directory again. Verify reads only the bundle and needs no CCSD.

## Trusted keys

A trusted key file is a PEM SubjectPublicKeyInfo P-256 public key, the form `ccsd-ctl signing-key public` writes (ccsd ADR 0040). It is public, not secret. The deploy side supplies it. `TrustedKey::read` refuses any other file, curve or encoding as `trusted key <path>`. More than one trusted key is allowed, so a key change can overlap.

## Content types

`content_type` gives a bundle file's content type by its extension. These are all of them:

| Extension | Content type |
|---|---|
| `js`, `mjs` | `text/javascript; charset=utf-8` |
| `css` | `text/css; charset=utf-8` |
| `html` | `text/html; charset=utf-8` |
| `json` | `application/json; charset=utf-8` |
| `svg` | `image/svg+xml` |
| `png` | `image/png` |
| `woff2` | `font/woff2` |

A file with any other extension, or with none, has no content type. `sign` refuses it, and so does `melt-web-host` at start ([web-host.md](web-host.md)). `manifest.json` and `manifest.sig` are bundle metadata, not dist files, and are not checked. `verify` does not check types. A new extension is added when a consumer needs it.

`is_hashed` says whether a name carries a content hash.

## Command

```text
melt web-bundle verify --bundle <dir> --trusted-key <file>... --env <name> --name <name> [--served-version <n>]
```

`verify` exits 0 and prints the version, build id and fingerprint. It exits 1 with `refused: <name>` on stderr. A wrong command line exits 2. No flag takes a private key, a key file or key bytes, and no environment variable is read. There is no `keygen`.

## Tests

`cargo test --locked -p melt-web-bundle` and `cargo test --locked -p melt-cli --test web_bundle`. These sign with `TestSigner` (`crates/melt-web-bundle/tests/support/mod.rs`), a P-256 key made in memory that is never written to a file. `--test web_bundle` also holds the `sign` refusal of a file with no content type, and shows that `melt` does not contact CCSD for it.

`cargo test --locked -p melt-cli --test web_bundle_ccsd` builds and starts the shipped `ccsd` and `ccsd-ctl`. It signs a bundle, verifies it with the public key file and reads the audit record. It checks that Melt and CCSD agree on the golden manifest, the format byte and the domain. It checks each named failure, and it scans every file under the test site except the CCSD key store for the bytes of an imported private key, with a planted copy found both in a plain directory and in the CCSD directory outside the store. Defeat run, a request of format 1 (a transaction payload) instead of format 2: CCSD refuses it as `Malformed`, so `melt` would print `ccsd refused (code 112): Malformed`. It is never `wrong key class`, because CCSD parses the payload as a transaction before it reads the key class. `cargo test --locked -p melt-cli --bin melt web_bundle_ccsd` asserts the line of every refusal branch of `src/web_bundle_ccsd.rs` (the module is in the `melt` binary, so `--lib` runs none of it).

Not proven: two UIDs on the real binaries (a key owned by another UID stands in), and a deployed host. Evidence tier: advisory.

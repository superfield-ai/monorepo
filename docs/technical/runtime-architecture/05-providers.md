# 5. Providers

## The trait

`melt-runtime` starts no container itself. It calls `fastenv::Backend`, a trait in the fastenv library. The library ships two implementations. `Native` speaks the seam over the socket. `Docker`, behind the cargo feature `docker` and off by default, drives the Docker CLI and API. `melt-runtime` links the library and fuses credentials, telemetry, deploys, and the scheduler on top. In melt's code the trait is used under the name `Provider`.

```rust
pub trait Provider: Send + Sync {
    fn pull(&self, digest: &Digest) -> Result<Manifest, ProviderError>;
    fn create(&self, spec: &ServiceSpec) -> Result<Created, ProviderError>;   // Created carries the uid
    fn start(&self, name: &str) -> Result<Started, ProviderError>;           // Started carries container id, pid, cgroup
    fn stop(&self, name: &str, grace: Duration) -> Result<Exit, ProviderError>;
    fn signal(&self, name: &str, sig: Signal) -> Result<(), ProviderError>;
    fn status(&self, name: &str) -> Result<Status, ProviderError>;
    fn logs(&self, name: &str, from: u64) -> Result<Box<dyn Read + Send>, ProviderError>;
    fn exec(&self, name: &str, cmd: &[String]) -> Result<Exit, ProviderError>;
    fn events(&self) -> Result<Box<dyn Iterator<Item = Event> + Send>, ProviderError>;
    fn adopt(&self) -> Result<Vec<Status>, ProviderError>;                   // what is already running
    fn capabilities(&self) -> Capabilities;                                  // what this provider refuses by name
}
```

`ProviderError::Refused { field, reason }` names the spec field a provider cannot honour. A provider never drops a field in silence.

## Two implementations

|                    | `Native`                      | `Docker`                                                          |
| ------------------ | ----------------------------- | ----------------------------------------------------------------- |
| Transport          | the seam over a unix socket   | the Docker CLI for lifecycle, the Docker API for events and stats |
| Default            | yes                           | no                                                                |
| Role               | production                    | testing, debugging, the on-ramp and off-ramp                      |
| Tier in the record | `grant`, `trusted`, or `root` | `docker`, with the engine version                                 |
| Lives in           | `fastenv`, always             | `fastenv`, feature `docker`, off by default                       |

A third, `LocalProvider`, wraps today's launcher during the move and is deleted when `Native` becomes the default (chapter 12).

## Choosing a provider

The deploy spec names it once.

```yaml
runtime:
  provider: fastenv # or docker
  root: /var/lib/melt
```

`melt deploy` refuses a spec that names a provider the host cannot give, by name, before anything changes. There is no fallback from fastenv to Docker or back. The release record names the provider, so a status, a rollback, and an adopt all use the same one.

## The fused contract

The in-house runtime fuses telemetry and credentials into every container. That fusion is an environment contract, not launcher magic. Both providers meet it, so an app moves between them without change.

| Fused piece            | `Native`                                                                              | `Docker`                                                                           |
| ---------------------- | ------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| Trace context and OTLP | `telemetry` in `create`; fastenv sets `OTEL_EXPORTER_OTLP_ENDPOINT` and `TRACEPARENT` | same two env vars, set by `melt-runtime`                                           |
| Credentials            | `files` in `create`, mounted read-only at `/run/secrets/<name>`                       | `--mount type=bind,ro` to the same path                                            |
| CCSD proxy             | the proxy socket in `files` at `/run/ccsd/proxy.sock`                                 | the same bind mount                                                                |
| Scrubbed env           | the seam forwards only `env`                                                          | `--env` only for named keys, nothing inherited                                     |
| Health                 | the seam's probe, reported through `events`                                           | a `melt-runtime` probe loop against the published port                             |
| Limits                 | cgroup v2 values written by the service                                               | `--memory`, `--pids-limit`, `--cpus`                                               |
| Network                | `network.egress` list                                                                 | a user-defined network with the collector attached, and `--network none` otherwise |
| Identity               | PID 1 is the image user; the record names the tier                                    | the record names `docker` and the engine version                                   |
| Gauges                 | the service's sampler                                                                 | `docker stats`, marked `superfield.source=docker`                                  |

What the Docker provider refuses, by name: the `trusted` tier's path supervisor, warm-tree forks, a signed run record, and per-connection caller identity on the socket. CCSD's binding on Docker is weaker and the record says so (chapter 7).

## Deploys on top

`melt deploy` keeps its shape (`melt/docs/design/deploy.md`): jobs in order, then services, health gates, eager rollback to the previous digest, an audit record, `deployments.jsonl`. It gains `runtime.provider` and the `workers` block of chapter 6. Its adopt-on-restart path uses `Provider::adopt`.

## The on-ramp and the off-ramp

- `melt deploy export compose <spec.yaml>` writes a Compose file that reproduces the spec under the Docker provider's contract.
- `melt deploy import compose <file>` writes a deploy spec from a Compose file.

Both are lossy in the named fields above. Each command prints every field it loses or invents, so a user leaving Melt knows what they give up, and a user arriving knows what they gain.

## Where this chapter's facts will live

`melt/docs/design/runtime.md` becomes the provider document when the launcher moves. `melt/docs/design/deploy.md` gains the provider and workers fields.

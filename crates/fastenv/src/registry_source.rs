//! Live registry source seam for the layer cache. Explicitly unsupported: it refuses every request.
use crate::backend::IncarnationId;
use crate::layer_cache::{Described, DescriptorSource, SourceRefusal, SourceRequest};

// Plan: fastenv-registry-live-source
// Intent: a `DescriptorSource` backed by the installed authorized registry transport, with authority
//         derived from verified job/controller enrollment and rechecked on every cache hit.
// Approach: implement the existing `layer_cache::DescriptorSource` trait, so the cache's bounded
//           unpack/pin/GC paths stay unchanged. FastEnv never links ctl crates or reads blob paths.
// Status: unsupported placeholder. `describe` always refuses with `AuthorityUnavailable`; nothing
//         constructs it in production code. `FixtureSource` remains the only working source.
#[derive(Debug, Clone)]
pub struct JobRegistryGrant {
    pub principal: String,
    pub incarnation: IncarnationId,
    pub repository: String,
}
#[derive(Debug, Default)]
pub struct LiveRegistrySource {
    _unsupported: (),
}
impl DescriptorSource for LiveRegistrySource {
    type Grant = JobRegistryGrant;
    fn describe(
        &self,
        _grant: &JobRegistryGrant,
        _req: &SourceRequest<'_>,
        _now: u64,
    ) -> Result<Described, SourceRefusal> {
        Err(SourceRefusal::AuthorityUnavailable)
    }
}

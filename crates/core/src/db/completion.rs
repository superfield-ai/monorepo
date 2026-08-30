use super::Database;
use crate::plan::schema::{CompletionFact, CompletionResolution, CompletionSource};

impl Database {
    /// Completion time as a client-facing fact, including how much of it the
    /// current load actually knows. A dormant record has only the month named
    /// by its archive path; thawing it replaces that with the file's exact
    /// instant and resolver provenance.
    pub fn completion_fact(&self, id: &str) -> Option<CompletionFact> {
        let feature = self.features.get(id)?;
        if !feature.status.is_done() {
            return None;
        }
        let state = self.store.borrow();
        if let Some(completed_at) = state.completed.features.get(id).copied() {
            return Some(CompletionFact {
                completed_at,
                source: if state.completed.guessed_features.contains(id) {
                    CompletionSource::Guessed
                } else {
                    CompletionSource::Established
                },
                resolution: CompletionResolution::Exact,
            });
        }
        feature.archived_at.map(|completed_at| CompletionFact {
            completed_at,
            source: if state.dormant.features.contains_key(id) {
                CompletionSource::Unknown
            } else {
                CompletionSource::Established
            },
            resolution: if state.dormant.features.contains_key(id) {
                CompletionResolution::Month
            } else {
                CompletionResolution::Exact
            },
        })
    }

    /// Restore completion provenance carried by an export before its first
    /// save. The completion resolver then uses this as its top rung instead of
    /// asking git again and possibly changing an established answer.
    pub fn seed_completion_fact(&mut self, id: &str, completed_at: u64, source: CompletionSource) {
        let mut state = self.store.borrow_mut();
        state
            .completed
            .features
            .insert(id.to_string(), completed_at);
        if source == CompletionSource::Guessed {
            state.completed.guessed_features.insert(id.to_string());
        } else {
            state.completed.guessed_features.remove(id);
        }
    }
}

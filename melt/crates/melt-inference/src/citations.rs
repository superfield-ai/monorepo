//! Provider citations, returned typed in `RequestMode::Citations`. A citation points into one of the request's
//! documents by its index, and carries the text the provider says it cited and where it sits.

use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Citation {
    /// Index into the request's `documents`.
    pub document_index: usize,
    pub cited_text: String,
    pub location: CitationLocation,
}

/// `Debug` gives the location and the length of the cited text, never the text, which comes from a document.
impl std::fmt::Debug for Citation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Citation")
            .field("document_index", &self.document_index)
            .field("cited_text_bytes", &self.cited_text.len())
            .field("location", &self.location)
            .finish()
    }
}

/// Where a citation sits in its document. Ranges are start inclusive, end exclusive, in the unit the provider names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CitationLocation {
    /// Character offsets into a plain-text document.
    Chars { start: u64, end: u64 },
    /// Page numbers of a paged document.
    Pages { start: u64, end: u64 },
    /// Content block indexes of a document given as blocks.
    Blocks { start: u64, end: u64 },
}

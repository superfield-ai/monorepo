//! A read-only page as data: the entities, fields and views it shows. Hero Pass scaffold
//! (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! The model is the shape a Chord domain spec binds to (catalog entities and their fields), so a product can
//! draw a page as a fixed page today and hand the same model to a generated surface later. Nothing in this
//! crate reads the model yet: no validator, service, renderer or wire message uses it.

use std::fmt;

use serde_json::Value;

// Plan: docs/prototypes/forge-prototype-plan.md §5 Melt row 2 (generated surfaces that can draw the forge's
//       read-only pages); decision 1; §4.8
// Intent: one page model that a fixed page and a generated surface both draw from.
// Approach: the model names catalog entities and fields only. It has no action type at all, so a page built
//           from it can hold no control that changes state. `to_domain_spec` would emit a Chord
//           `runtimeVersion` 1 spec whose only capability is `view.navigate`, to pass through
//           `validate_spec` and `scope_surface` like any other spec.
// Status: proposed scaffold; not yet implemented. `to_domain_spec` always refuses. `shape_errors` is a plain
//         check of the model's own references and proves nothing about the Chord contract.
/// One field of an entity, by the name the catalog gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldModel {
    pub name: &'static str,
    pub label: &'static str,
}

/// One catalog entity a page reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityModel {
    pub name: &'static str,
    /// The catalog operation that reads its rows.
    pub read_operation: &'static str,
    pub fields: &'static [FieldModel],
}

/// One view of a page: a table of one entity. `opens` names the view a row leads to, which is the only
/// thing a reader can do. It moves a cursor and writes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewModel {
    pub id: &'static str,
    pub title: &'static str,
    pub entity: &'static str,
    /// The fields shown, in order. Each is a field of `entity`.
    pub columns: &'static [&'static str],
    pub opens: Option<&'static str>,
}

/// A read-only page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOnlyPageModel {
    pub id: &'static str,
    pub title: &'static str,
    pub entities: &'static [EntityModel],
    pub views: &'static [ViewModel],
}

/// Why a page model cannot become a generated surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageModelError {
    /// A view names an entity, a field or a view the model does not hold.
    Shape(String),
    /// The step from a model to a Chord domain spec is not built.
    GeneratedSurfaceNotBuilt,
}

impl fmt::Display for PageModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PageModelError::Shape(what) => write!(f, "page model shape: {what}"),
            PageModelError::GeneratedSurfaceNotBuilt => write!(
                f,
                "a generated surface cannot draw a read-only page model yet \
                 (docs/prototypes/forge-prototype-plan.md, section 5, Melt)"
            ),
        }
    }
}

impl std::error::Error for PageModelError {}

impl ReadOnlyPageModel {
    /// Every reference in the model that does not resolve inside it.
    pub fn shape_errors(&self) -> Vec<PageModelError> {
        let mut errors = Vec::new();
        for view in self.views {
            match self.entities.iter().find(|e| e.name == view.entity) {
                None => errors.push(PageModelError::Shape(format!(
                    "view {} names entity {}, which the page does not hold",
                    view.id, view.entity
                ))),
                Some(entity) => {
                    for column in view.columns {
                        if !entity.fields.iter().any(|f| f.name == *column) {
                            errors.push(PageModelError::Shape(format!(
                                "view {} shows {}.{}, which is not a field",
                                view.id, view.entity, column
                            )));
                        }
                    }
                }
            }
            if let Some(next) = view.opens {
                if !self.views.iter().any(|v| v.id == next) {
                    errors.push(PageModelError::Shape(format!(
                        "view {} opens view {next}, which the page does not hold",
                        view.id
                    )));
                }
            }
        }
        errors
    }

    /// The Chord domain spec that draws this page. Always refused: a shape error first, then the missing step.
    pub fn to_domain_spec(&self) -> Result<Value, PageModelError> {
        if let Some(e) = self.shape_errors().into_iter().next() {
            return Err(e);
        }
        Err(PageModelError::GeneratedSurfaceNotBuilt)
    }
}

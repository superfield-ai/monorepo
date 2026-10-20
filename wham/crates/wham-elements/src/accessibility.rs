use serde::{Deserialize, Serialize};

// Re-export role-independent core primitives so callers can import everything
// from a single module path.
pub use wham_core::accessibility::{A11yNode, A11yState, A11yTree};

/// ARIA roles recognised by the wham element layer.
///
/// The concrete role type used with [`A11yNode<A11yRole>`] and
/// [`A11yTree<A11yRole>`].  `wham-core` itself never references this enum —
/// it is deliberately restricted to the element layer.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum A11yRole {
    Form,
    Group,
    Label,
    TextBox,
    CheckBox,
    RadioButton,
    Button,
    ComboBox,
    /// A modal or non-modal dialog drawn in the overlay layer.
    Dialog,
    /// A popup menu drawn in the overlay layer.
    Menu,
    /// A generic named region with its own scroll.
    Region,
    /// A fixed top bar.
    Banner,
    /// A navigation sidebar.
    Navigation,
    /// A complementary sidebar.
    Complementary,
    /// The main content region.
    Main,
    /// A sortable list.
    List,
    /// An item of a sortable list.
    ListItem,
    /// The separator between two panes of a split view.
    Separator,
}

/// Convenience alias: an [`A11yNode`] whose role is [`A11yRole`].
pub type A11yNodeEl = A11yNode<A11yRole>;

/// Convenience alias: an [`A11yTree`] whose role is [`A11yRole`].
pub type A11yTreeEl = A11yTree<A11yRole>;

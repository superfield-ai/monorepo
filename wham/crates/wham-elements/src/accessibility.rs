use serde::{Deserialize, Serialize};

// Re-export role-independent core primitives so callers can import everything
// from a single module path.
pub use wham_core::accessibility::{A11yNode, A11ySort, A11yState, A11yTree};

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
    /// Text box that takes an ISO `YYYY-MM-DD` date. ARIA has no date role, so the
    /// DOM mirror renders it as `role="textbox"` with a date format hint.
    DateField,
    CheckBox,
    RadioButton,
    Button,
    ComboBox,
    /// Data table container (`role="table"`).
    Table,
    /// Row of a table (`role="row"`).
    Row,
    /// Data cell of a row (`role="cell"`).
    Cell,
    /// Header cell of a column (`role="columnheader"`).
    ColumnHeader,
    /// Ordered or unordered list (`role="list"`).
    List,
    /// Entry of a list (`role="listitem"`).
    ListItem,
    /// Informational banner message (`role="banner"`).
    Banner,
    /// Non-urgent status message (`role="status"`).
    Status,
    /// Urgent message such as an error (`role="alert"`).
    Alert,
    /// Navigational link (`role="link"`).
    Link,
    /// One tab of a tab strip (`role="tab"`).
    Tab,
    /// Container of tabs (`role="tablist"`).
    TabList,
    /// Named page section (`role="region"`).
    Region,
    /// A modal or non-modal dialog drawn in the overlay layer.
    Dialog,
    /// A popup menu drawn in the overlay layer.
    Menu,
    /// A navigation sidebar.
    Navigation,
    /// A complementary sidebar.
    Complementary,
    /// The main content region.
    Main,
    /// The separator between two panes of a split view.
    Separator,
}

/// Convenience alias: an [`A11yNode`] whose role is [`A11yRole`].
pub type A11yNodeEl = A11yNode<A11yRole>;

/// Convenience alias: an [`A11yTree`] whose role is [`A11yRole`].
pub type A11yTreeEl = A11yTree<A11yRole>;

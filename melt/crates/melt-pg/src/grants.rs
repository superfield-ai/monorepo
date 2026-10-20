//! The rights a role holds on a table. The grant layer in `melt-data` declares them, and a pool records them, so
//! `Pools` can tell two roles on one database apart.

use std::collections::BTreeMap;

/// What a role may do with a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rights {
    /// `SELECT` only.
    ReadOnly,
    /// `INSERT` only. The role cannot read, update, or delete the rows it writes.
    InsertOnly,
    /// `SELECT`, `INSERT`, `UPDATE`, and `DELETE`.
    ReadWrite,
}

impl Rights {
    /// The privileges the grant names, as SQL.
    pub fn privileges(self) -> &'static str {
        match self {
            Rights::ReadOnly => "SELECT",
            Rights::InsertOnly => "INSERT",
            Rights::ReadWrite => "SELECT, INSERT, UPDATE, DELETE",
        }
    }

    /// Whether the role may write rows, so it needs the sequences that serial columns draw from.
    pub fn writes(self) -> bool {
        !matches!(self, Rights::ReadOnly)
    }
}

/// A role's rights, keyed by table name. Empty when the pool declares none.
pub type Grants = BTreeMap<String, Rights>;

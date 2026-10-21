//! Roles and nesting of the accessibility tree returned by `Ui::end_frame`.

use ui_core::theme::Theme;
use ui_core::ui::{
    KeyValueEntry, StatusTone, TableColumn, TableModel, TableState, TimelineEntry, Tone, Ui,
};
use ui_core::{A11yNode, A11yRole, A11ySort, A11yTree, Link};

fn collect<'a>(
    node: &'a A11yNode<A11yRole>,
    role: A11yRole,
    out: &mut Vec<&'a A11yNode<A11yRole>>,
) {
    if node.role == role {
        out.push(node);
    }
    for c in &node.children {
        collect(c, role, out);
    }
}

fn all(tree: &A11yTree<A11yRole>, role: A11yRole) -> Vec<&A11yNode<A11yRole>> {
    let mut out = Vec::new();
    collect(&tree.root, role, &mut out);
    out
}

fn table_model(rows: usize) -> TableModel {
    TableModel {
        columns: vec![
            TableColumn::new("ref", "Reference", true),
            TableColumn::new("owner", "Owner", true),
            TableColumn::new("note", "Note", false),
        ],
        rows: (0..rows)
            .map(|i| vec![format!("PO-{i}"), "ops-a".to_string(), "n".to_string()])
            .collect(),
    }
}

fn scene(ui: &mut Ui, table: &mut TableState) -> A11yTree<A11yRole> {
    ui.begin_frame(vec![], 800.0, 1200.0, 1.0, 0.0);
    ui.begin_region("Case overview");
    ui.banner(Tone::Info, "Case is open");
    ui.banner(Tone::Error, "Upload failed");
    ui.status(StatusTone::Success, "Cleared");
    ui.link(&Link::new("Open case", "/cases/PO-1042-1"));
    let tabs: Vec<String> = ["Overview", "History"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    ui.tabs("Case sections", &tabs, 1);
    ui.key_value_detail(&[
        KeyValueEntry::new("Owner", "ops-a"),
        KeyValueEntry::new("Status", "Detected"),
    ]);
    ui.timeline(&[
        TimelineEntry::new("2026-10-13T09:01:00Z", "ops-a", "Opened", None),
        TimelineEntry::new(
            "2026-10-13T09:05:00Z",
            "ops-b",
            "Assigned",
            Some("To ops-b".into()),
        ),
    ]);
    ui.end_region();
    let model = table_model(1000);
    ui.table("queue", &model, table, 200.0);
    ui.end_frame()
}

#[test]
fn every_widget_exposes_its_role() {
    let mut ui = Ui::new(800.0, 1200.0, Theme::default_light());
    let mut table = TableState::new();
    let tree = scene(&mut ui, &mut table);
    for (role, count) in [
        (A11yRole::Region, 1),
        (A11yRole::Banner, 1),
        (A11yRole::Alert, 1),
        (A11yRole::Status, 1),
        (A11yRole::Link, 1),
        (A11yRole::TabList, 1),
        (A11yRole::Tab, 2),
        (A11yRole::Table, 1),
        (A11yRole::ColumnHeader, 3),
    ] {
        assert_eq!(all(&tree, role).len(), count, "{role:?}");
    }
    assert_eq!(
        all(&tree, A11yRole::List).len(),
        2,
        "detail list and timeline"
    );
    assert_eq!(all(&tree, A11yRole::ListItem).len(), 4);
    assert!(!all(&tree, A11yRole::Row).is_empty());
    assert!(!all(&tree, A11yRole::Cell).is_empty());
    assert_eq!(all(&tree, A11yRole::Alert)[0].name, "Upload failed");
    assert_eq!(
        all(&tree, A11yRole::Link)[0].value.as_deref(),
        Some("/cases/PO-1042-1")
    );
}

#[test]
fn table_nests_rows_and_cells_with_indexes() {
    let mut ui = Ui::new(800.0, 1200.0, Theme::default_light());
    let mut table = TableState::new();
    let tree = scene(&mut ui, &mut table);
    let tables = all(&tree, A11yRole::Table);
    let t = tables[0];
    // 1,000 data rows plus the header row.
    assert_eq!(t.state.row_count, Some(1001));
    let rows: Vec<_> = t.children.iter().collect();
    assert!(
        rows.iter().all(|r| r.role == A11yRole::Row),
        "table holds rows"
    );
    // Header row first, with column headers only.
    let header = rows[0];
    assert_eq!(header.state.row_index, Some(1));
    assert_eq!(header.children.len(), 3);
    assert!(header
        .children
        .iter()
        .all(|c| c.role == A11yRole::ColumnHeader));
    assert_eq!(header.children[0].state.sort, Some(A11ySort::None));
    assert_eq!(header.children[2].state.sort, None, "unsortable column");
    // Only visible rows are mirrored, far fewer than 1,000.
    assert!(rows.len() > 2 && rows.len() < 40, "{} rows", rows.len());
    for (i, r) in rows.iter().enumerate().skip(1) {
        assert_eq!(r.state.row_index, Some(i as u32 + 1));
        assert_eq!(r.children.len(), 3);
        assert!(r.children.iter().all(|c| c.role == A11yRole::Cell));
    }
    assert_eq!(rows[1].children[0].name, "PO-0");
}

#[test]
fn sorted_header_reports_direction() {
    let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
    let mut state = TableState::new();
    state.sort = vec![ui_core::ui::SortKey::new(
        "owner",
        ui_core::ui::SortDirection::Descending,
    )];
    ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
    ui.table("queue", &table_model(3), &mut state, 200.0);
    let tree = ui.end_frame();
    let heads = all(&tree, A11yRole::ColumnHeader);
    assert_eq!(heads[1].state.sort, Some(A11ySort::Descending));
    assert_eq!(heads[0].state.sort, Some(A11ySort::None));
}

#[test]
fn selected_row_and_tab_report_selected() {
    let mut ui = Ui::new(800.0, 1200.0, Theme::default_light());
    let mut table = TableState::new();
    table.selected = Some(0);
    let tree = scene(&mut ui, &mut table);
    let rows = all(&tree, A11yRole::Row);
    assert!(rows[1].state.selected, "first data row");
    assert!(!rows[2].state.selected);
    let tabs = all(&tree, A11yRole::Tab);
    assert!(!tabs[0].state.selected);
    assert!(tabs[1].state.selected);
}

#[test]
fn tabs_nest_under_tablist_and_lists_hold_items() {
    let mut ui = Ui::new(800.0, 1200.0, Theme::default_light());
    let mut table = TableState::new();
    let tree = scene(&mut ui, &mut table);
    let tablist = all(&tree, A11yRole::TabList)[0];
    assert_eq!(tablist.name, "Case sections");
    assert!(tablist.children.iter().all(|c| c.role == A11yRole::Tab));
    for list in all(&tree, A11yRole::List) {
        assert!(!list.children.is_empty());
        assert!(list.children.iter().all(|c| c.role == A11yRole::ListItem));
    }
    // Everything in the scene except the table sits inside the region.
    let region = all(&tree, A11yRole::Region)[0];
    assert_eq!(region.name, "Case overview");
    assert_eq!(region.children.len(), 7);
    assert_eq!(tree.root.children.len(), 2, "region and table");
}

#[test]
fn flat_widget_list_keeps_only_real_widgets() {
    let mut ui = Ui::new(800.0, 1200.0, Theme::default_light());
    let mut table = TableState::new();
    let tree = scene(&mut ui, &mut table);
    let ids: Vec<u64> = tree.flatten().iter().map(|n| n.id).collect();
    // Every widget is in the tree.
    assert!(ui.widgets().iter().all(|w| ids.contains(&w.id)));
    // Containers and cells are tree-only, so the flat list has no list, region or cell.
    assert!(ui.widgets().iter().all(|w| w.role != Some(A11yRole::Cell)
        && w.role != Some(A11yRole::List)
        && w.role != Some(A11yRole::Region)
        && w.role != Some(A11yRole::TabList)));
    assert!(ids.len() > ui.widgets().len() + 1);
}

#[test]
fn filter_row_nests_textboxes_between_header_and_data_rows() {
    let mut model = table_model(3);
    model.columns[0] = TableColumn::new("ref", "Reference", true).with_filterable(true);
    model.columns[1] = TableColumn::new("owner", "Owner", true).with_filterable(true);
    let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
    let mut state = TableState::new();
    ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
    ui.table("queue", &model, &mut state, 200.0);
    let tree = ui.end_frame();
    let table = all(&tree, A11yRole::Table)[0];
    assert_eq!(table.state.row_count, Some(5));
    let rows: Vec<_> = table.children.iter().collect();
    let indexes: Vec<_> = rows.iter().map(|r| r.state.row_index).collect();
    assert_eq!(indexes, [Some(1), Some(2), Some(3), Some(4), Some(5)]);
    assert!(rows[0]
        .children
        .iter()
        .all(|c| c.role == A11yRole::ColumnHeader));
    let filter_row = rows[1];
    assert!(filter_row.children.iter().all(|c| c.role == A11yRole::Cell));
    let names: Vec<_> = filter_row
        .children
        .iter()
        .flat_map(|c| c.children.iter())
        .map(|t| {
            assert_eq!(t.role, A11yRole::TextBox);
            t.name.as_str()
        })
        .collect();
    assert_eq!(names, ["Filter Reference", "Filter Owner"]);
    assert_eq!(rows[2].children[0].name, "PO-0");
}

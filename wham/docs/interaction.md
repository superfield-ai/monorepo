# Interaction and layout machinery

`ui-core` ships the generic interaction and layout pieces a kit needs: an overlay layer, a focus trap, drag and drop that waits for the application, collapsible regions and multi-region layouts. Nothing here has a look of its own beyond the theme tokens every widget already uses. A kit that imports wham decides the look. The code is in `crates/ui-core/src/ui/interaction.rs`.

## Overlay layer

```rust
if self.dialog_open {
    let rect = ui.centered_rect(360.0, 220.0);
    let response = ui.begin_overlay("Confirm", rect, OverlayOptions::dialog());
    ui.label("Confirm the change?");
    if ui.button("Cancel") { self.dialog_open = false; }
    if ui.button("Confirm") { self.dialog_open = false; }
    ui.end_overlay();
    if response.dismiss_requested { self.dialog_open = false; }
}
```

- The application owns the open state. It shows the overlay by calling `begin_overlay` each frame, and closes it by not calling it.
- Everything between `begin_overlay` and `end_overlay` draws above every other widget, including widgets emitted after `end_overlay`. The batch keeps overlay segments and draws them after the base layer.
- `OverlayOptions::dialog()` draws a scrim, traps focus, and dismisses on Escape or on a press outside the panel. `OverlayOptions::popup()` is the same without a scrim, for menus. Each field can be set by hand.
- With a scrim, pointer events outside the panel never reach the widgets under it. Without one, they do, so a click on another button both dismisses the popup and fires the button.
- While an overlay traps focus, every key event goes to it. Tab and Shift+Tab cycle through its widgets only and skip labels. When the overlay opens, focus moves to its first focusable widget. When it closes, focus returns to the widget focused before it opened.
- Escape sets `dismiss_requested` and is consumed. An open dropdown inside the overlay takes Escape first.
- A focused button fires on Enter or Space, so a dialog works from the keyboard.
- The overlay's accessibility node has the role in `OverlayOptions::role`, `Dialog` or `Menu`, and holds the overlay's widgets as children.

## Drag and drop that waits for the application

```rust
let request = ui
    .sortable_list("Tasks", &self.items)
    .or_else(|| ui.drop_zone("Archive", 48.0));
if let Some(request) = request {
    self.send_to_server(request); // apply to self.items when the server confirms
}
```

- `sortable_list` draws the items it is given and never reorders them. A drop returns `DragRequest::Reorder { list, from, to }`, where `to` is the index the item will have after the move. The items stay as given until the application passes new items. The ghost that follows the pointer and the insertion marker are the only visual changes during a drag.
- `drop_zone` accepts the dragged item on release and returns `DragRequest::MoveTo { item, from_list, from_index, zone }`.
- A press that moves less than four logical pixels is a click and focuses the item. A release outside any list or drop zone cancels the drag.
- Keyboard "move to": Space or Enter grabs the focused item. ArrowUp, ArrowDown, Home and End move the proposed position, drawn as an insertion marker. Enter drops and returns the same `Reorder` request. Escape cancels. While an item is grabbed, Tab to a drop zone and press Enter to return a `MoveTo` request.
- Items need distinct labels within one list. Their ids come from the list label and the item label, so focus follows an item when the application reorders.
- Roles: the list is `List`, each item is `ListItem` with a value that reads its position and, when grabbed, the keyboard instructions. A grabbed item is `selected`. A drop zone is a `Group` whose value says it is a drop target.

## Collapsible regions

```rust
if ui.begin_collapsible("Projects", &mut self.projects_open) {
    ui.button("Alpha");
}
ui.end_collapsible();
```

The header is a `Button` with `expanded` state. It toggles on click, Enter or Space. When expanded, the widgets until `end_collapsible` form a `Region` named after the header. Call `end_collapsible` either way.

## Layout regions

A scroll region is distinct from `begin_region(label)`, the plain `region` landmark that flows in the page layout. Every scroll region has its own scroll state, keyed by its label. The wheel over a region scrolls it, unless a region inside it took the wheel first. A scrollbar appears when the content overflows. Widgets inside a region lay out within it with eight logical pixels of padding and are clipped to it.

| Call                                                                      | Regions it makes                                      | Roles                         |
| ------------------------------------------------------------------------- | ----------------------------------------------------- | ----------------------------- |
| `begin_scroll_region(label, rect, role)` / `end_scroll_region()`                        | One region at any rect                                | The `RegionRole` given        |
| `begin_top_bar(label, height)` / `end_top_bar()`                          | A bar at the layout cursor, content continues below   | `Banner`                      |
| `begin_columns(label, weights, height)` / `next_column()` / `end_columns()` | One region per weight, side by side                   | `Region`                      |
| `begin_sidebar_layout(label, width, height, role)` / `begin_sidebar_main()` / `end_sidebar_layout()` | A sidebar beside a main region | The role given, then `Main`   |
| `begin_split(label, &mut ratio, height)` / `split_second()` / `end_split()` | Two panes with a separator the user can drag or move with ArrowLeft and ArrowRight | `Region`, `Region`, `Separator` |

`remaining_height()` gives the height left between the layout cursor and the bottom margin, so a shell fills the viewport under its top bar. The canvas itself never scrolls, so a top bar stays fixed as long as the content under it lives in regions.

## Accessibility tree

`end_frame` nests widgets under the containers recorded during the frame: overlays, scroll regions, collapsible bodies and sortable lists. A widget with an explicit `parent`, such as a table cell or a plain region's content, keeps that parent. The host page's mirror in `examples/web/app.js` walks the tree at every depth and gives each role an element: `dialog` with `aria-modal`, `menu`, `region`, `banner`, `navigation`, `complementary`, `main`, `list`, `listitem` with `aria-selected`, and `separator` with `aria-valuetext`. A collapsible header carries `aria-expanded`.

## Tests

- Host tests in `crates/ui-core/src/ui/interaction.rs` cover the focus trap, Escape, the scrim, the popup, pointer and keyboard moves, drop zones, the collapsible, columns, the sidebar and the split.
- Browser tests in `crates/cdp-runner/tests/cdp.rs` drive the `workspace` demo scenario (`?scenario=workspace`): the focus trap and Escape, a drop that waits for the mock server, the keyboard move, and the landmarks. See [testing.md](testing.md).

//! Generic interaction and layout machinery for kits that import wham.
//!
//! - An overlay layer with an optional scrim, a focus trap and Escape handling. Dialogs and menus use it.
//! - Drag and drop that waits for the application: a drop emits a [`DragRequest`] and the dragged item stays where it
//!   is until the application changes its own state. A keyboard "move to" equivalent does the same with the keyboard.
//! - Collapsible regions, and layout regions with their own scroll: columns, a sidebar, a split view and a fixed top
//!   bar.
//!
//! Every container and widget here exposes an accessibility role. Nothing here has a look of its own beyond the
//! theme tokens every widget already uses. A kit decides the look.

use super::*;
use wham_core::theme::TextRole;

/// The landmark role a layout region exposes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionRole {
    /// A fixed top bar.
    Banner,
    /// A navigation sidebar.
    Navigation,
    /// A complementary sidebar.
    Complementary,
    /// The main content.
    Main,
    /// A plain named region.
    Region,
}

impl RegionRole {
    fn a11y(self) -> A11yRole {
        match self {
            RegionRole::Banner => A11yRole::Banner,
            RegionRole::Navigation => A11yRole::Navigation,
            RegionRole::Complementary => A11yRole::Complementary,
            RegionRole::Main => A11yRole::Main,
            RegionRole::Region => A11yRole::Region,
        }
    }
}

/// How an overlay behaves. Start from [`OverlayOptions::dialog`] or [`OverlayOptions::popup`].
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayOptions {
    /// The role of the overlay's accessibility node.
    pub role: A11yRole,
    /// A scrim over everything under the overlay. With a scrim, pointer events outside the panel never reach the
    /// widgets under it. Without one, they do.
    pub scrim: Option<Color>,
    /// Keep keyboard focus inside the overlay. Tab cycles through its widgets only, and every key event goes to it.
    pub trap_focus: bool,
    /// Escape asks to dismiss. The key is consumed. An open dropdown inside the overlay takes Escape first.
    pub escape_dismisses: bool,
    /// A left press outside the panel asks to dismiss.
    pub outside_click_dismisses: bool,
    /// Inner padding of the panel in logical pixels, before scaling.
    pub padding: f32,
}

impl OverlayOptions {
    /// A modal dialog: scrim, focus trap, Escape and a click on the scrim dismiss.
    pub fn dialog() -> Self {
        Self {
            role: A11yRole::Dialog,
            scrim: Some(Color::rgba(0.0, 0.0, 0.0, 0.4)),
            trap_focus: true,
            escape_dismisses: true,
            outside_click_dismisses: true,
            padding: 16.0,
        }
    }

    /// A popup such as a menu: no scrim, the keyboard goes to the popup, Escape and a click outside dismiss.
    pub fn popup() -> Self {
        Self {
            role: A11yRole::Menu,
            scrim: None,
            trap_focus: true,
            escape_dismisses: true,
            outside_click_dismisses: true,
            padding: 4.0,
        }
    }
}

/// What [`Ui::begin_overlay`] reports. The caller owns the open state and closes the overlay by not calling
/// `begin_overlay` next frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverlayResponse {
    /// Escape was pressed, or the pointer went down outside the panel, since the previous frame.
    pub dismiss_requested: bool,
    /// This is the first frame the overlay is shown.
    pub opened: bool,
}

/// A drop, or a keyboard move, that the application has to carry out. The list the item came from still shows the
/// item in its old place until the application changes the items it passes in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DragRequest {
    /// Move the item at `from` so that it ends at index `to` of the same list.
    Reorder {
        list: String,
        from: usize,
        to: usize,
    },
    /// Move an item out of its list into the named drop zone.
    MoveTo {
        item: String,
        from_list: String,
        from_index: usize,
        zone: String,
    },
}

/// A container recorded during the frame. The accessibility tree nests the widgets emitted between `start` and
/// `end` under it.
#[derive(Clone, Debug)]
pub(super) struct ContainerInfo {
    id: u64,
    role: A11yRole,
    label: String,
    value: Option<String>,
    rect: Rect,
    start: usize,
    end: usize,
    state: A11yState,
}

#[derive(Clone, Debug)]
struct OverlayRecord {
    id: u64,
    rect: Rect,
    options: OverlayOptions,
    /// The widget focused before the overlay opened. Focus returns to it when the overlay closes.
    return_focus: Option<u64>,
    start: usize,
    end: usize,
}

#[derive(Clone, Debug)]
struct RegionFrame {
    id: u64,
    rect: Rect,
    pad: f32,
    offset: f32,
    container: usize,
}

#[derive(Clone, Debug)]
struct ColumnsFrame {
    label: String,
    rects: Vec<Rect>,
    next: usize,
    open: bool,
}

#[derive(Clone, Debug)]
struct SidebarFrame {
    label: String,
    main: Rect,
}

#[derive(Clone, Debug)]
struct SplitFrame {
    label: String,
    second: Rect,
}

#[derive(Clone, Debug)]
struct PointerDrag {
    item_id: u64,
    item: String,
    list_id: u64,
    list: String,
    index: usize,
    pos: Vec2,
}

#[derive(Clone, Debug)]
struct KeyboardGrab {
    item_id: u64,
    item: String,
    list_id: u64,
    list: String,
    index: usize,
    proposed: usize,
}

/// Pointer movement, in logical pixels, before a press becomes a drag.
const DRAG_THRESHOLD: f32 = 4.0;

#[derive(Default)]
pub(super) struct Interaction {
    containers: Vec<ContainerInfo>,
    container_stack: Vec<usize>,
    /// Overlays shown last frame, bottom first.
    overlays_prev: Vec<OverlayRecord>,
    /// Overlays shown this frame, bottom first.
    overlays_now: Vec<OverlayRecord>,
    /// Indices into `overlays_now` of the overlays being built right now.
    overlay_open: Vec<usize>,
    /// Events routed to the topmost overlay of the previous frame.
    overlay_events: Vec<InputEvent>,
    /// Base events saved while an overlay's widgets are built, one entry per open overlay.
    base_events: Vec<Vec<InputEvent>>,
    dismiss_requested: bool,
    /// Widget index range whose widgets alone take Tab focus this frame.
    pub(super) focus_trap: Option<(usize, usize)>,
    /// Tab pressed this frame, read before any overlay took the events. `Some(shift)`.
    pub(super) tab_pressed: Option<bool>,
    /// Whether the left button was released this frame, read before routing.
    pointer_up: Option<Vec2>,
    /// The last pointer position seen this frame, read before routing.
    pointer_pos: Option<Vec2>,
    regions: Vec<RegionFrame>,
    collapsibles: Vec<bool>,
    columns: Vec<ColumnsFrame>,
    sidebars: Vec<SidebarFrame>,
    splits: Vec<SplitFrame>,
    /// The separator being dragged, if any.
    split_drag: Option<u64>,
    drag: Option<PointerDrag>,
    /// A left press on a drag item that has not moved far enough to become a drag.
    press: Option<(u64, Vec2)>,
    grab: Option<KeyboardGrab>,
}

impl Ui {
    // -----------------------------------------------------------------
    // Frame hooks
    // -----------------------------------------------------------------

    /// Called at the end of `begin_frame`. Reads the frame's events once, then routes them to the topmost overlay
    /// of the previous frame when one is open.
    pub(super) fn begin_interaction_frame(&mut self) {
        let it = &mut self.interaction;
        it.containers.clear();
        it.container_stack.clear();
        it.overlays_now.clear();
        it.overlay_open.clear();
        it.overlay_events.clear();
        it.base_events.clear();
        it.dismiss_requested = false;
        it.focus_trap = None;
        it.regions.clear();
        it.collapsibles.clear();
        it.columns.clear();
        it.sidebars.clear();
        it.splits.clear();
        it.tab_pressed = None;
        it.pointer_up = None;
        it.pointer_pos = None;
        for event in &self.events {
            match event {
                InputEvent::KeyDown {
                    code: KeyCode::Tab,
                    modifiers,
                } => it.tab_pressed = Some(modifiers.shift),
                InputEvent::PointerUp(ev) => {
                    it.pointer_pos = Some(ev.pos);
                    if ev.button == Some(PointerButton::Left) {
                        it.pointer_up = Some(ev.pos);
                    }
                }
                InputEvent::PointerDown(ev) | InputEvent::PointerMove(ev) => {
                    it.pointer_pos = Some(ev.pos);
                }
                _ => {}
            }
        }

        let Some(top) = it.overlays_prev.last().cloned() else {
            return;
        };
        let dropdown_open = self.dropdown_open.is_some();
        let mut base = Vec::new();
        let mut over = Vec::new();
        let mut dismiss = false;
        for event in self.events.drain(..) {
            match &event {
                InputEvent::PointerDown(ev)
                | InputEvent::PointerUp(ev)
                | InputEvent::PointerMove(ev) => {
                    if top.rect.contains(ev.pos) {
                        over.push(event);
                    } else {
                        if matches!(event, InputEvent::PointerDown(_))
                            && ev.button == Some(PointerButton::Left)
                            && top.options.outside_click_dismisses
                        {
                            dismiss = true;
                        }
                        if top.options.scrim.is_none() {
                            base.push(event);
                        }
                    }
                }
                InputEvent::PointerWheel { pos, .. } => {
                    if top.rect.contains(*pos) {
                        over.push(event);
                    } else if top.options.scrim.is_none() {
                        base.push(event);
                    }
                }
                InputEvent::KeyDown {
                    code: KeyCode::Escape,
                    ..
                } if top.options.escape_dismisses && !dropdown_open => {
                    dismiss = true;
                }
                _ => {
                    if top.options.trap_focus {
                        over.push(event);
                    } else {
                        base.push(event);
                    }
                }
            }
        }
        self.events = base;
        it.overlay_events = over;
        it.dismiss_requested = dismiss;
    }

    /// Called from `end_frame` after keyboard navigation. Returns focus after an overlay closes, draws the drag
    /// ghost, and ends a pointer drag on release.
    pub(super) fn end_interaction_frame(&mut self) {
        // Close any overlay the caller forgot to end, so the frame stays consistent.
        while !self.interaction.overlay_open.is_empty() {
            self.end_overlay();
        }
        let closed: Vec<OverlayRecord> = self
            .interaction
            .overlays_prev
            .iter()
            .filter(|prev| {
                !self
                    .interaction
                    .overlays_now
                    .iter()
                    .any(|now| now.id == prev.id)
            })
            .cloned()
            .collect();
        for record in closed {
            if let Some(target) = record.return_focus {
                if self.widgets.iter().any(|w| w.id == target) {
                    self.focused = Some(target);
                }
            } else if self
                .focused
                .is_some_and(|f| !self.widgets.iter().any(|w| w.id == f))
            {
                self.focused = None;
            }
        }
        let now = std::mem::take(&mut self.interaction.overlays_now);
        self.interaction.overlays_prev = now;

        if let Some(drag) = self.interaction.drag.clone() {
            self.draw_drag_ghost(&drag);
        }
        if self.interaction.pointer_up.is_some() {
            self.interaction.drag = None;
            self.interaction.press = None;
            self.interaction.split_drag = None;
        }
    }

    /// The accessibility tree. A widget or accessibility-only node whose `parent` names another node nests
    /// under it. Every other node nests under the innermost container (overlay, region, list, collapsible)
    /// whose widget range holds it. The rest sit under the form root, in emission order.
    pub(super) fn build_a11y_tree(&self, bounds: Rect) -> A11yTree<A11yRole> {
        use std::collections::HashMap;
        let containers = &self.interaction.containers;
        // Position of each item in the flat emission order: a container and an extra node come just
        // before the widget they were added ahead of. Outer containers come first at the same position.
        struct Item<'a> {
            id: u64,
            parent: Option<u64>,
            at: usize,
            container: Option<usize>,
            node: A11yNode<A11yRole>,
            _w: Option<&'a WidgetInfo>,
        }
        let innermost = |at: usize, except: Option<usize>| -> Option<u64> {
            let mut best: Option<usize> = None;
            for (ci, c) in containers.iter().enumerate() {
                if Some(ci) == except || c.start > at || at >= c.end {
                    continue;
                }
                let inner = match best {
                    None => true,
                    Some(b) => {
                        let bc = &containers[b];
                        c.start >= bc.start
                            && c.end <= bc.end
                            && (c.start, c.end) != (bc.start, bc.end)
                            || (c.start, c.end) == (bc.start, bc.end) && ci > b
                    }
                };
                if inner {
                    best = Some(ci);
                }
            }
            best.map(|b| containers[b].id)
        };
        let mut items: Vec<Item> = Vec::new();
        for (ci, c) in containers.iter().enumerate() {
            // The enclosing container of a container: the innermost one whose range contains this range.
            let parent = containers
                .iter()
                .enumerate()
                .filter(|(oi, o)| {
                    *oi != ci
                        && o.start <= c.start
                        && c.end <= o.end
                        && ((o.start, o.end) != (c.start, c.end) || *oi < ci)
                })
                .min_by_key(|(_, o)| (o.end - o.start, std::cmp::Reverse(o.start)))
                .map(|(_, o)| o.id);
            items.push(Item {
                id: c.id,
                parent,
                at: c.start,
                container: Some(ci),
                node: A11yNode {
                    id: c.id,
                    role: c.role,
                    name: c.label.clone(),
                    value: c.value.clone(),
                    bounds: c.rect,
                    state: c.state.clone(),
                    children: Vec::new(),
                },
                _w: None,
            });
        }
        for (at, e) in &self.a11y_extra {
            items.push(Item {
                id: e.id,
                parent: e.parent.or_else(|| innermost(*at, None)),
                at: *at,
                container: None,
                node: A11yNode {
                    id: e.id,
                    role: e.role.unwrap_or_else(|| widget_role(e)),
                    name: e.label.clone(),
                    value: e.value.clone(),
                    bounds: e.rect,
                    state: e.state.clone(),
                    children: Vec::new(),
                },
                _w: Some(e),
            });
        }
        for (i, w) in self.widgets.iter().enumerate() {
            items.push(Item {
                id: w.id,
                parent: w.parent.or_else(|| innermost(i, None)),
                at: i,
                container: None,
                node: A11yNode {
                    id: w.id,
                    role: w.role.unwrap_or_else(|| widget_role(w)),
                    name: w.label.clone(),
                    value: w.value.clone(),
                    bounds: w.rect,
                    state: w.state.clone(),
                    children: Vec::new(),
                },
                _w: Some(w),
            });
        }
        // Stable order: by position; at one position containers (outer first) then extra nodes then the widget.
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by(|&a, &b| {
            let (ia, ib) = (&items[a], &items[b]);
            ia.at
                .cmp(&ib.at)
                .then_with(|| match (ia.container, ib.container) {
                    (Some(ca), Some(cb)) => {
                        let (ra, rb) = (&containers[ca], &containers[cb]);
                        rb.end.cmp(&ra.end).then(ca.cmp(&cb))
                    }
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => a.cmp(&b),
                })
        });
        let mut index: HashMap<u64, usize> = HashMap::with_capacity(items.len());
        for &i in &order {
            index.entry(items[i].id).or_insert(i);
        }
        let mut kids: Vec<Vec<usize>> = vec![Vec::new(); items.len()];
        let mut roots = Vec::new();
        for &i in &order {
            match items[i].parent.and_then(|p| index.get(&p)).copied() {
                Some(p) if p != i => kids[p].push(i),
                _ => roots.push(i),
            }
        }
        fn build(items: &[Item], kids: &[Vec<usize>], i: usize) -> A11yNode<A11yRole> {
            let mut node = items[i].node.clone();
            node.children = kids[i].iter().map(|&c| build(items, kids, c)).collect();
            node
        }
        A11yTree {
            root: A11yNode {
                id: 1,
                role: A11yRole::Form,
                name: "Form".to_string(),
                value: None,
                bounds,
                state: A11yState::default(),
                children: roots.into_iter().map(|i| build(&items, &kids, i)).collect(),
            },
        }
    }

    fn open_container(&mut self, id: u64, role: A11yRole, label: &str, rect: Rect) -> usize {
        let idx = self.interaction.containers.len();
        self.interaction.containers.push(ContainerInfo {
            id,
            role,
            label: label.to_string(),
            value: None,
            rect,
            start: self.widgets.len(),
            end: usize::MAX,
            state: A11yState::default(),
        });
        self.interaction.container_stack.push(idx);
        idx
    }

    fn close_container(&mut self) -> Option<usize> {
        let idx = self.interaction.container_stack.pop()?;
        self.interaction.containers[idx].end = self.widgets.len();
        Some(idx)
    }

    /// Whether Enter or Space went down this frame.
    pub(super) fn activation_key_pressed(&self) -> bool {
        self.events.iter().any(|event| {
            matches!(
                event,
                InputEvent::KeyDown {
                    code: KeyCode::Enter,
                    ..
                }
            ) || matches!(event, InputEvent::KeyDown { code: KeyCode::Other(c), .. } if c == "Space")
        })
    }

    fn key_pressed(&self, code: &KeyCode) -> bool {
        self.events
            .iter()
            .any(|event| matches!(event, InputEvent::KeyDown { code: c, .. } if c == code))
    }

    // -----------------------------------------------------------------
    // Overlay layer
    // -----------------------------------------------------------------

    /// A rect of `w` by `h` logical pixels centered in the viewport.
    pub fn centered_rect(&self, w: f32, h: f32) -> Rect {
        let w = w.min(self.viewport.x);
        let h = h.min(self.viewport.y);
        Rect::new(
            ((self.viewport.x - w) * 0.5).round(),
            ((self.viewport.y - h) * 0.5).round(),
            w,
            h,
        )
    }

    /// Begin an overlay panel at `rect`. Widgets emitted until [`Ui::end_overlay`] draw above every other widget,
    /// laid out inside the panel. The caller shows the overlay by calling this each frame it is open, and closes it
    /// by not calling it. Focus returns to the widget focused before the overlay opened.
    pub fn begin_overlay(
        &mut self,
        label: &str,
        rect: Rect,
        options: OverlayOptions,
    ) -> OverlayResponse {
        let id = self.hash_id(label);
        let prev = self
            .interaction
            .overlays_prev
            .iter()
            .find(|r| r.id == id)
            .cloned();
        let is_top_prev = self.interaction.overlays_prev.last().map(|r| r.id) == Some(id);
        let mut response = OverlayResponse {
            dismiss_requested: false,
            opened: prev.is_none(),
        };
        let overlay_events = if is_top_prev {
            response.dismiss_requested = self.interaction.dismiss_requested;
            std::mem::take(&mut self.interaction.overlay_events)
        } else {
            // A new overlay, or one under the top: it sees no event this frame.
            Vec::new()
        };
        let base = std::mem::replace(&mut self.events, overlay_events);
        self.interaction.base_events.push(base);

        let return_focus = match &prev {
            Some(p) => p.return_focus,
            None => self.focused,
        };
        self.batch.begin_overlay();
        if let Some(color) = options.scrim {
            self.batch.push_quad(
                Quad {
                    rect: Rect::new(0.0, 0.0, self.viewport.x, self.viewport.y),
                    uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                    color,
                    flags: 0,
                },
                Material::Solid,
                None,
            );
        }
        self.batch.push_quad(
            Quad {
                rect,
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: self.theme.colors.surface,
                flags: 0,
            },
            Material::Solid,
            None,
        );
        let pad = options.padding * self.scale;
        self.layout_stack.push(self.layout.clone());
        self.layout = Layout::new(rect.x + pad, rect.y + pad, (rect.w - 2.0 * pad).max(0.0));
        self.clip_stack.push(rect);
        self.active_clip = Some(rect);
        self.push_id(label);
        self.open_container(id, options.role, label, rect);
        let idx = self.interaction.overlays_now.len();
        self.interaction.overlays_now.push(OverlayRecord {
            id,
            rect,
            options,
            return_focus,
            start: self.widgets.len(),
            end: usize::MAX,
        });
        self.interaction.overlay_open.push(idx);
        response
    }

    /// End the overlay begun by [`Ui::begin_overlay`]. Moves focus into the overlay if it traps focus and focus is
    /// outside it.
    pub fn end_overlay(&mut self) {
        let Some(idx) = self.interaction.overlay_open.pop() else {
            return;
        };
        let end = self.widgets.len();
        self.interaction.overlays_now[idx].end = end;
        let start = self.interaction.overlays_now[idx].start;
        let trap = self.interaction.overlays_now[idx].options.trap_focus;
        self.pop_id();
        if let Some(outer) = self.layout_stack.pop() {
            self.layout = outer;
        }
        self.clip_stack.pop();
        self.active_clip = self.clip_stack.last().copied();
        self.close_container();
        if trap {
            // The innermost open overlay keeps the trap.
            if self.interaction.focus_trap.is_none() {
                self.interaction.focus_trap = Some((start, end));
            }
            let inside = self.widgets[start..end]
                .iter()
                .any(|w| Some(w.id) == self.focused);
            if !inside {
                self.focused = self.widgets[start..end]
                    .iter()
                    .find(|w| w.kind != WidgetKind::Label)
                    .map(|w| w.id);
            }
        }
        if let Some(base) = self.interaction.base_events.pop() {
            self.events = base;
        }
        if self.interaction.overlay_open.is_empty() {
            self.batch.end_overlay();
        }
    }

    // -----------------------------------------------------------------
    // Collapsible regions
    // -----------------------------------------------------------------

    /// A header that toggles `*expanded` on click, Enter or Space. Returns `*expanded`. When expanded, widgets until
    /// [`Ui::end_collapsible`] form a region named after the header. Call `end_collapsible` either way.
    pub fn begin_collapsible(&mut self, label: &str, expanded: &mut bool) -> bool {
        let rect = self
            .layout
            .next_rect(self.row_height(TextRole::Label, 32.0));
        let id = self.hash_id(label);
        let clicked = self.rect_pressed(id, rect) && self.rect_released(id, rect);
        if clicked {
            self.focused = Some(id);
        }
        let focused = self.focused == Some(id);
        if clicked || (focused && self.activation_key_pressed()) {
            *expanded = !*expanded;
        }
        let clip = self.effective_clip();
        self.batch.push_quad(
            Quad {
                rect,
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: self.theme.colors.surface,
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        let marker = if *expanded { "\u{25BE}" } else { "\u{25B8}" };
        self.batch.text_runs.push(TextRun {
            style: self.theme.text_styles.label.clone(),
            rect: Rect::new(rect.x + 8.0, rect.y, rect.w - 16.0, rect.h),
            text: format!("{} {}", marker, label),
            color: self.theme.colors.text,
            font_size: self.theme.font_px(TextRole::Label, 15.0, self.scale),
            clip,
        });
        self.widgets.push(WidgetInfo {
            id,
            role: None,
            parent: None,
            kind: WidgetKind::Disclosure,
            label: label.to_string(),
            value: None,
            rect,
            state: A11yState {
                focused,
                expanded: *expanded,
                ..A11yState::default()
            },
        });
        self.interaction.collapsibles.push(*expanded);
        if *expanded {
            self.push_id(label);
            let region_id = self.hash_id("region");
            self.open_container(region_id, A11yRole::Region, label, rect);
        }
        *expanded
    }

    /// End the collapsible begun by [`Ui::begin_collapsible`].
    pub fn end_collapsible(&mut self) {
        if self.interaction.collapsibles.pop() == Some(true) {
            self.pop_id();
            if let Some(idx) = self.close_container() {
                let c = &mut self.interaction.containers[idx];
                let top = c.rect.y + c.rect.h;
                c.rect = Rect::new(
                    c.rect.x,
                    top,
                    c.rect.w,
                    (self.layout.cursor.y - top).max(0.0),
                );
            }
        }
    }

    // -----------------------------------------------------------------
    // Layout regions
    // -----------------------------------------------------------------

    /// Height left between the layout cursor and the bottom margin of the viewport.
    pub fn remaining_height(&self) -> f32 {
        let bottom = self.viewport.y - 24.0 - self.safe_area[2];
        (bottom - self.layout.cursor.y).max(0.0)
    }

    /// Begin a region at `rect` with its own scroll. Widgets until [`Ui::end_scroll_region`] lay out inside it and are
    /// clipped to it. The wheel over the region scrolls it, unless a region inside it took the wheel first.
    pub fn begin_scroll_region(&mut self, label: &str, rect: Rect, role: RegionRole) -> u64 {
        let id = self.hash_id(label);
        let pad = 8.0 * self.scale;
        let state = self.scroll_states.entry(id).or_default();
        state.container_height = rect.h;
        state.clamp_offset();
        let offset = state.offset;
        let container = self.open_container(id, role.a11y(), label, rect);
        self.layout_stack.push(self.layout.clone());
        self.layout = Layout::new(
            rect.x + pad,
            rect.y + pad - offset,
            (rect.w - 2.0 * pad).max(0.0),
        );
        let clip = match self.active_clip {
            Some(parent) => parent
                .intersect(rect)
                .unwrap_or(Rect::new(rect.x, rect.y, 0.0, 0.0)),
            None => rect,
        };
        self.clip_stack.push(clip);
        self.active_clip = Some(clip);
        self.push_id(label);
        self.interaction.regions.push(RegionFrame {
            id,
            rect,
            pad,
            offset,
            container,
        });
        id
    }

    /// End the region begun by [`Ui::begin_scroll_region`]. Measures the content, applies the wheel, draws a scrollbar
    /// when the content overflows.
    pub fn end_scroll_region(&mut self) {
        let Some(frame) = self.interaction.regions.pop() else {
            return;
        };
        self.pop_id();
        let content_bottom = self.layout.cursor.y;
        if let Some(outer) = self.layout_stack.pop() {
            self.layout = outer;
        }
        let clip = self.clip_stack.pop();
        self.active_clip = self.clip_stack.last().copied();
        self.interaction.containers[frame.container].end = self.widgets.len();
        let _ = self.interaction.container_stack.pop();
        let mut delta = 0.0;
        let rect = frame.rect;
        self.events.retain(|event| match event {
            InputEvent::PointerWheel { pos, delta: d, .. } if rect.contains(*pos) => {
                delta += d.y;
                false
            }
            _ => true,
        });
        let state = match self.scroll_states.get_mut(&frame.id) {
            Some(s) => s,
            None => return,
        };
        state.content_height = content_bottom - (rect.y + frame.pad - frame.offset) + frame.pad;
        state.offset += delta;
        state.velocity = 0.0;
        state.clamp_offset();
        if state.content_height > state.container_height {
            let state = state.clone();
            self.draw_scrollbar(rect, &state, clip);
        }
    }

    /// The scrollbar of a scroll container or region whose content overflows.
    pub(super) fn draw_scrollbar(
        &mut self,
        container_rect: Rect,
        state: &ScrollState,
        clip: Option<Rect>,
    ) {
        let track_w = 6.0;
        let track_rect = Rect::new(
            container_rect.x + container_rect.w - track_w - 2.0,
            container_rect.y,
            track_w,
            container_rect.h,
        );
        self.batch.push_quad(
            Quad {
                rect: track_rect,
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: Color::rgba(0.0, 0.0, 0.0, 0.05),
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        let ratio = state.container_height / state.content_height;
        let thumb_h = (ratio * container_rect.h).max(20.0);
        let scroll_range = state.content_height - state.container_height;
        let thumb_y = if scroll_range > 0.0 {
            container_rect.y + (state.offset / scroll_range) * (container_rect.h - thumb_h)
        } else {
            container_rect.y
        };
        self.batch.push_quad(
            Quad {
                rect: Rect::new(track_rect.x, thumb_y, track_w, thumb_h),
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: Color::rgba(0.0, 0.0, 0.0, 0.2),
                flags: 0,
            },
            Material::Solid,
            clip,
        );
    }

    /// A fixed bar of `height` at the current layout position, role `banner`, with its own scroll. The content
    /// after [`Ui::end_top_bar`] starts below it. Put that content in regions so the bar stays put while it scrolls.
    pub fn begin_top_bar(&mut self, label: &str, height: f32) -> u64 {
        let rect = self.layout.next_rect(height);
        self.begin_scroll_region(label, rect, RegionRole::Banner)
    }

    /// End the top bar begun by [`Ui::begin_top_bar`].
    pub fn end_top_bar(&mut self) {
        self.end_scroll_region();
    }

    /// Begin side-by-side columns of `height`, with widths in proportion to `weights`. Call [`Ui::next_column`]
    /// before each column's widgets, then [`Ui::end_columns`]. Each column is a region with its own scroll.
    pub fn begin_columns(&mut self, label: &str, weights: &[f32], height: f32) {
        let rect = self.layout.next_rect(height);
        let gap = 12.0 * self.scale;
        let n = weights.len().max(1) as f32;
        let total: f32 = weights.iter().copied().filter(|w| *w > 0.0).sum();
        let total = if total > 0.0 { total } else { n };
        let avail = (rect.w - gap * (n - 1.0)).max(0.0);
        let mut x = rect.x;
        let mut rects = Vec::with_capacity(weights.len());
        for w in weights {
            let w = if *w > 0.0 { *w } else { 1.0 };
            let cw = avail * w / total;
            rects.push(Rect::new(x, rect.y, cw, rect.h));
            x += cw + gap;
        }
        if rects.is_empty() {
            rects.push(rect);
        }
        self.push_id(label);
        self.interaction.columns.push(ColumnsFrame {
            label: label.to_string(),
            rects,
            next: 0,
            open: false,
        });
    }

    /// Start the next column. Returns its region id, or `None` when every column has been used.
    pub fn next_column(&mut self) -> Option<u64> {
        let frame = self.interaction.columns.last().cloned()?;
        if frame.open {
            self.end_scroll_region();
        }
        if frame.next >= frame.rects.len() {
            if let Some(f) = self.interaction.columns.last_mut() {
                f.open = false;
            }
            return None;
        }
        let rect = frame.rects[frame.next];
        let name = format!("{} column {}", frame.label, frame.next + 1);
        let id = self.begin_scroll_region(&name, rect, RegionRole::Region);
        if let Some(f) = self.interaction.columns.last_mut() {
            f.next += 1;
            f.open = true;
        }
        Some(id)
    }

    /// End the columns begun by [`Ui::begin_columns`].
    pub fn end_columns(&mut self) {
        if let Some(frame) = self.interaction.columns.pop() {
            if frame.open {
                self.end_scroll_region();
            }
            self.pop_id();
        }
    }

    /// Begin a sidebar of `sidebar_width` beside a main region, both `height` tall with their own scroll. Emit the
    /// sidebar's widgets, call [`Ui::begin_sidebar_main`], emit the main widgets, then [`Ui::end_sidebar_layout`].
    pub fn begin_sidebar_layout(
        &mut self,
        label: &str,
        sidebar_width: f32,
        height: f32,
        sidebar_role: RegionRole,
    ) -> u64 {
        let rect = self.layout.next_rect(height);
        let gap = 12.0 * self.scale;
        let side_w = sidebar_width.min(rect.w);
        let side = Rect::new(rect.x, rect.y, side_w, rect.h);
        let main = Rect::new(
            rect.x + side_w + gap,
            rect.y,
            (rect.w - side_w - gap).max(0.0),
            rect.h,
        );
        self.push_id(label);
        self.interaction.sidebars.push(SidebarFrame {
            label: label.to_string(),
            main,
        });
        self.begin_scroll_region(&format!("{} sidebar", label), side, sidebar_role)
    }

    /// End the sidebar and begin the main region, role `main`.
    pub fn begin_sidebar_main(&mut self) -> Option<u64> {
        let frame = self.interaction.sidebars.last().cloned()?;
        self.end_scroll_region();
        Some(self.begin_scroll_region(
            &format!("{} main", frame.label),
            frame.main,
            RegionRole::Main,
        ))
    }

    /// End the layout begun by [`Ui::begin_sidebar_layout`].
    pub fn end_sidebar_layout(&mut self) {
        if self.interaction.sidebars.pop().is_some() {
            self.end_scroll_region();
            self.pop_id();
        }
    }

    /// Begin a split view of `height`: two regions side by side with a separator at `*ratio` of the width.
    /// Dragging the separator, or pressing the arrow keys while it is focused, changes `*ratio`. Emit the first
    /// pane, call [`Ui::split_second`], emit the second pane, then [`Ui::end_split`].
    pub fn begin_split(&mut self, label: &str, ratio: &mut f32, height: f32) -> u64 {
        let rect = self.layout.next_rect(height);
        let sep_w = 8.0 * self.scale;
        let sep_label = format!("{} separator", label);
        let sep_id = self.hash_id(&sep_label);
        *ratio = ratio.clamp(0.1, 0.9);
        let sep_x = |r: f32| rect.x + rect.w * r - sep_w * 0.5;
        let hit = Rect::new(sep_x(*ratio) - 4.0, rect.y, sep_w + 8.0, rect.h);
        if self.rect_pressed(sep_id, hit) {
            self.focused = Some(sep_id);
            self.interaction.split_drag = Some(sep_id);
        }
        if self.interaction.split_drag == Some(sep_id) {
            if let Some(pos) = self.interaction.pointer_pos {
                if rect.w > 0.0 {
                    *ratio = ((pos.x - rect.x) / rect.w).clamp(0.1, 0.9);
                }
            }
        }
        let focused = self.focused == Some(sep_id);
        if focused {
            if self.key_pressed(&KeyCode::ArrowLeft) {
                *ratio = (*ratio - 0.05).clamp(0.1, 0.9);
            }
            if self.key_pressed(&KeyCode::ArrowRight) {
                *ratio = (*ratio + 0.05).clamp(0.1, 0.9);
            }
        }
        let sep_rect = Rect::new(sep_x(*ratio), rect.y, sep_w, rect.h);
        let first = Rect::new(rect.x, rect.y, (sep_rect.x - rect.x).max(0.0), rect.h);
        let second_x = sep_rect.x + sep_w;
        let second = Rect::new(
            second_x,
            rect.y,
            (rect.x + rect.w - second_x).max(0.0),
            rect.h,
        );
        let clip = self.effective_clip();
        self.batch.push_quad(
            Quad {
                rect: sep_rect,
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: Color::rgba(
                    self.theme.colors.text_muted.r,
                    self.theme.colors.text_muted.g,
                    self.theme.colors.text_muted.b,
                    0.3,
                ),
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        self.widgets.push(WidgetInfo {
            role: None,
            parent: None,
            id: sep_id,
            kind: WidgetKind::Separator,
            label: sep_label,
            value: Some(format!("{}%", (*ratio * 100.0).round() as i32)),
            rect: sep_rect,
            state: A11yState {
                focused,
                ..A11yState::default()
            },
        });
        self.push_id(label);
        self.interaction.splits.push(SplitFrame {
            label: label.to_string(),
            second,
        });
        self.begin_scroll_region(&format!("{} first", label), first, RegionRole::Region)
    }

    /// End the first pane and begin the second.
    pub fn split_second(&mut self) -> Option<u64> {
        let frame = self.interaction.splits.last().cloned()?;
        self.end_scroll_region();
        Some(self.begin_scroll_region(
            &format!("{} second", frame.label),
            frame.second,
            RegionRole::Region,
        ))
    }

    /// End the split view begun by [`Ui::begin_split`].
    pub fn end_split(&mut self) {
        if self.interaction.splits.pop().is_some() {
            self.end_scroll_region();
            self.pop_id();
        }
    }

    // -----------------------------------------------------------------
    // Drag and drop
    // -----------------------------------------------------------------

    /// The label of the item being dragged with the pointer, or grabbed with the keyboard.
    pub fn dragged_item(&self) -> Option<&str> {
        self.interaction
            .drag
            .as_ref()
            .map(|d| d.item.as_str())
            .or_else(|| self.interaction.grab.as_ref().map(|g| g.item.as_str()))
    }

    /// A list whose items can be reordered by dragging, or with the keyboard: Space or Enter grabs the focused item,
    /// the arrow keys pick the new position, Enter drops, Escape cancels. The list never moves an item itself. A drop
    /// returns a [`DragRequest::Reorder`] and the items stay as given until the application passes new `items`.
    /// Items need distinct labels within one list.
    pub fn sortable_list(&mut self, label: &str, items: &[String]) -> Option<DragRequest> {
        let list_id = self.hash_id(label);
        let item_h = 36.0 * self.scale;
        let list_top = self.layout.cursor.y;
        let list_x = self.layout.cursor.x;
        let list_w = self.layout.width;
        let container = self.open_container(
            list_id,
            A11yRole::List,
            label,
            Rect::new(list_x, list_top, list_w, 0.0),
        );
        self.push_id(label);
        let pointer_pos = self.interaction.pointer_pos;
        let pointer_up = self.interaction.pointer_up;
        let mut rects = Vec::with_capacity(items.len());
        let mut request = None;
        for (i, item) in items.iter().enumerate() {
            let rect = self.layout.next_rect(item_h);
            let id = self.hash_id(item);
            rects.push(rect);
            let hit = self.touch_rect(rect);
            for event in &self.events {
                if let InputEvent::PointerDown(ev) = event {
                    if ev.button == Some(PointerButton::Left) && hit.contains(ev.pos) {
                        self.interaction.press = Some((id, ev.pos));
                        self.focused = Some(id);
                        self.active = Some(id);
                    }
                }
            }
            if let (Some((pid, p0)), Some(pos)) = (self.interaction.press, pointer_pos) {
                if pid == id {
                    let dx = pos.x - p0.x;
                    let dy = pos.y - p0.y;
                    if (dx * dx + dy * dy).sqrt() > DRAG_THRESHOLD * self.scale {
                        self.interaction.press = None;
                        self.interaction.grab = None;
                        self.interaction.drag = Some(PointerDrag {
                            item_id: id,
                            item: item.clone(),
                            list_id,
                            list: label.to_string(),
                            index: i,
                            pos,
                        });
                    }
                }
            }
            if let Some(drag) = self.interaction.drag.as_mut() {
                if drag.item_id == id {
                    if let Some(pos) = pointer_pos {
                        drag.pos = pos;
                    }
                }
            }
            let focused = self.focused == Some(id);
            let grabbed = self
                .interaction
                .grab
                .as_ref()
                .is_some_and(|g| g.item_id == id);
            if focused {
                if grabbed {
                    let mut drop = false;
                    let mut cancel = false;
                    let mut proposed = self
                        .interaction
                        .grab
                        .as_ref()
                        .map(|g| g.proposed)
                        .unwrap_or(i);
                    for event in &self.events {
                        if let InputEvent::KeyDown { code, .. } = event {
                            match code {
                                KeyCode::ArrowUp => proposed = proposed.saturating_sub(1),
                                KeyCode::ArrowDown => {
                                    proposed = (proposed + 1).min(items.len().saturating_sub(1))
                                }
                                KeyCode::Home => proposed = 0,
                                KeyCode::End => proposed = items.len().saturating_sub(1),
                                KeyCode::Enter => drop = true,
                                KeyCode::Escape => cancel = true,
                                _ => {}
                            }
                        }
                    }
                    if let Some(g) = self.interaction.grab.as_mut() {
                        g.proposed = proposed;
                    }
                    if drop {
                        if proposed != i {
                            request = Some(DragRequest::Reorder {
                                list: label.to_string(),
                                from: i,
                                to: proposed,
                            });
                        }
                        self.interaction.grab = None;
                    } else if cancel {
                        self.interaction.grab = None;
                    }
                } else if self.activation_key_pressed() {
                    self.interaction.grab = Some(KeyboardGrab {
                        item_id: id,
                        item: item.clone(),
                        list_id,
                        list: label.to_string(),
                        index: i,
                        proposed: i,
                    });
                }
            }
            let grabbed = self
                .interaction
                .grab
                .as_ref()
                .is_some_and(|g| g.item_id == id);
            let dragging = self
                .interaction
                .drag
                .as_ref()
                .is_some_and(|d| d.item_id == id);
            let clip = self.effective_clip();
            let mut bg = self.theme.colors.surface;
            if dragging {
                bg.a *= 0.5;
            }
            self.batch.push_quad(
                Quad {
                    rect,
                    uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                    color: bg,
                    flags: 0,
                },
                Material::Solid,
                clip,
            );
            if grabbed {
                let p = self.theme.colors.primary;
                self.batch.push_quad(
                    Quad {
                        rect,
                        uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                        color: Color::rgba(p.r, p.g, p.b, 0.15),
                        flags: 0,
                    },
                    Material::Solid,
                    clip,
                );
            }
            // A grip glyph marks the row as movable.
            self.batch.text_runs.push(TextRun {
                style: self.theme.text_styles.label.clone(),
                rect: Rect::new(rect.x + 8.0, rect.y, 16.0, rect.h),
                text: "\u{2261}".to_string(),
                color: self.theme.colors.text_muted,
                font_size: self.theme.font_px(TextRole::Label, 15.0, self.scale),
                clip,
            });
            self.batch.text_runs.push(TextRun {
                style: self.theme.text_styles.label.clone(),
                rect: Rect::new(rect.x + 28.0, rect.y, (rect.w - 36.0).max(0.0), rect.h),
                text: item.clone(),
                color: self.theme.colors.text,
                font_size: self.theme.font_px(TextRole::Label, 15.0, self.scale),
                clip,
            });
            let value = if grabbed {
                let proposed = self
                    .interaction
                    .grab
                    .as_ref()
                    .map(|g| g.proposed)
                    .unwrap_or(i);
                Some(format!(
                    "Grabbed. Position {} of {}. Arrow keys move, Enter drops, Escape cancels.",
                    proposed + 1,
                    items.len()
                ))
            } else {
                Some(format!(
                    "Position {} of {}. Space grabs.",
                    i + 1,
                    items.len()
                ))
            };
            self.widgets.push(WidgetInfo {
                id,
                role: None,
                parent: None,
                kind: WidgetKind::DragItem,
                label: item.clone(),
                value,
                rect,
                state: A11yState {
                    focused,
                    selected: grabbed,
                    ..A11yState::default()
                },
            });
        }
        self.pop_id();
        let list_rect = Rect::new(
            list_x,
            list_top,
            list_w,
            (self.layout.cursor.y - list_top).max(0.0),
        );
        // Insertion marker for a keyboard grab in this list.
        if let Some(g) = self.interaction.grab.clone() {
            if g.list_id == list_id && g.proposed != g.index {
                let y = if g.proposed < g.index {
                    rects[g.proposed].y
                } else {
                    rects[g.proposed].y + rects[g.proposed].h
                };
                self.draw_insertion_marker(list_rect, y);
            }
        }
        // Pointer drag over this list: marker, and the drop on release.
        if let Some(drag) = self.interaction.drag.clone() {
            if drag.list_id == list_id && list_rect.contains(drag.pos) {
                let to = target_index(&rects, drag.index, drag.pos.y);
                let others: Vec<Rect> = rects
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != drag.index)
                    .map(|(_, r)| *r)
                    .collect();
                let y = if to < others.len() {
                    others[to].y
                } else {
                    others.last().map(|r| r.y + r.h).unwrap_or(list_rect.y)
                };
                if to != drag.index {
                    self.draw_insertion_marker(list_rect, y);
                }
                if let Some(up) = pointer_up {
                    if list_rect.contains(up) && to != drag.index {
                        request = Some(DragRequest::Reorder {
                            list: label.to_string(),
                            from: drag.index,
                            to,
                        });
                    }
                }
            }
        }
        self.interaction.containers[container].end = self.widgets.len();
        self.interaction.containers[container].rect = list_rect;
        let _ = self.interaction.container_stack.pop();
        request
    }

    /// A target of `height` that accepts the dragged item on release, or the grabbed item on Enter while the zone
    /// is focused. Returns a [`DragRequest::MoveTo`]; the item stays in its list until the application moves it.
    pub fn drop_zone(&mut self, label: &str, height: f32) -> Option<DragRequest> {
        let rect = self.layout.next_rect(height);
        let id = self.hash_id(label);
        let clicked = self.rect_pressed(id, rect) && self.rect_released(id, rect);
        if clicked {
            self.focused = Some(id);
        }
        let focused = self.focused == Some(id);
        let hovering = self
            .interaction
            .drag
            .as_ref()
            .is_some_and(|d| rect.contains(d.pos));
        let mut request = None;
        if let Some(drag) = self.interaction.drag.clone() {
            if let Some(up) = self.interaction.pointer_up {
                if rect.contains(up) {
                    request = Some(DragRequest::MoveTo {
                        item: drag.item,
                        from_list: drag.list,
                        from_index: drag.index,
                        zone: label.to_string(),
                    });
                }
            }
        }
        if focused && self.interaction.grab.is_some() && self.key_pressed(&KeyCode::Enter) {
            let grab = self.interaction.grab.take().unwrap();
            request = Some(DragRequest::MoveTo {
                item: grab.item,
                from_list: grab.list,
                from_index: grab.index,
                zone: label.to_string(),
            });
        }
        let clip = self.effective_clip();
        let p = self.theme.colors.primary;
        self.batch.push_quad(
            Quad {
                rect,
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: Color::rgba(p.r, p.g, p.b, if hovering { 0.2 } else { 0.08 }),
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        self.batch.text_runs.push(TextRun {
            style: self.theme.text_styles.label.clone(),
            rect: Rect::new(rect.x + 8.0, rect.y, (rect.w - 16.0).max(0.0), rect.h),
            text: label.to_string(),
            color: self.theme.colors.text_muted,
            font_size: self.theme.font_px(TextRole::Label, 15.0, self.scale),
            clip,
        });
        let armed = self.interaction.drag.is_some() || self.interaction.grab.is_some();
        self.widgets.push(WidgetInfo {
            id,
            role: None,
            parent: None,
            kind: WidgetKind::DropZone,
            label: label.to_string(),
            value: Some(if armed {
                "Drop target. Enter drops the grabbed item here.".to_string()
            } else {
                "Drop target.".to_string()
            }),
            rect,
            state: A11yState {
                focused,
                ..A11yState::default()
            },
        });
        request
    }

    fn draw_insertion_marker(&mut self, list_rect: Rect, y: f32) {
        let clip = self.effective_clip();
        self.batch.push_quad(
            Quad {
                rect: Rect::new(list_rect.x, y - 1.0, list_rect.w, 2.0),
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: self.theme.colors.primary,
                flags: 0,
            },
            Material::Solid,
            clip,
        );
    }

    /// The dragged item's label following the pointer, above everything.
    fn draw_drag_ghost(&mut self, drag: &PointerDrag) {
        let font_size = self.theme.font_px(TextRole::Label, 15.0, self.scale);
        let label_style = self.theme.text_styles.label.clone();
        let text_w = self.text_width(&drag.item, &label_style, font_size);
        let rect = Rect::new(
            drag.pos.x + 12.0,
            drag.pos.y + 12.0,
            text_w + 16.0,
            28.0 * self.scale,
        );
        let was_in_overlay = self.batch.in_overlay();
        self.batch.begin_overlay();
        let mut bg = self.theme.colors.surface;
        bg.a = 0.9;
        self.batch.push_quad(
            Quad {
                rect,
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: bg,
                flags: 0,
            },
            Material::Solid,
            None,
        );
        self.batch.text_runs.push(TextRun {
            style: self.theme.text_styles.label.clone(),
            rect: Rect::new(rect.x + 8.0, rect.y, text_w, rect.h),
            text: drag.item.clone(),
            color: self.theme.colors.text,
            font_size,
            clip: None,
        });
        if !was_in_overlay {
            self.batch.end_overlay();
        }
    }
}

/// The index the item at `from` would have after a drop at pointer height `y`: the number of other items whose
/// center is above `y`.
fn target_index(rects: &[Rect], from: usize, y: f32) -> usize {
    rects
        .iter()
        .enumerate()
        .filter(|(i, r)| *i != from && r.center().y < y)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wham_core::input::{Modifiers, PointerEvent};
    use wham_core::theme::Theme;

    fn ui() -> Ui {
        Ui::new(800.0, 600.0, Theme::default_light())
    }

    fn key(code: KeyCode) -> InputEvent {
        InputEvent::KeyDown {
            code,
            modifiers: Modifiers::default(),
        }
    }

    fn shift_tab() -> InputEvent {
        InputEvent::KeyDown {
            code: KeyCode::Tab,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        }
    }

    fn pointer(pos: Vec2) -> PointerEvent {
        PointerEvent {
            pos,
            button: Some(PointerButton::Left),
            modifiers: Modifiers::default(),
        }
    }

    fn click(pos: Vec2) -> Vec<InputEvent> {
        vec![
            InputEvent::PointerDown(pointer(pos)),
            InputEvent::PointerUp(pointer(pos)),
        ]
    }

    fn down(pos: Vec2) -> InputEvent {
        InputEvent::PointerDown(pointer(pos))
    }

    fn mv(pos: Vec2) -> InputEvent {
        InputEvent::PointerMove(PointerEvent {
            pos,
            button: None,
            modifiers: Modifiers::default(),
        })
    }

    fn up(pos: Vec2) -> InputEvent {
        InputEvent::PointerUp(pointer(pos))
    }

    fn focused_label(ui: &Ui) -> Option<String> {
        ui.widgets()
            .iter()
            .find(|w| Some(w.id) == ui.focused_id())
            .map(|w| w.label.clone())
    }

    // ----- A dialog the app owns -------------------------------------------------------------

    struct DialogApp {
        open: bool,
        note: TextBuffer,
        confirmed: bool,
    }

    impl DialogApp {
        fn new() -> Self {
            Self {
                open: false,
                note: TextBuffer::new(""),
                confirmed: false,
            }
        }

        fn frame(&mut self, ui: &mut Ui, events: Vec<InputEvent>, t: f64) -> A11yTree<A11yRole> {
            ui.begin_frame(events, 800.0, 600.0, 1.0, t);
            ui.label("Page");
            if ui.button("Open dialog") {
                self.open = true;
            }
            if ui.button("Other button") {
                self.confirmed = false;
            }
            if self.open {
                let rect = ui.centered_rect(300.0, 200.0);
                let response = ui.begin_overlay("Confirm", rect, OverlayOptions::dialog());
                ui.label("Confirm?");
                ui.text_input("Note", &mut self.note, "note");
                if ui.button("Cancel") {
                    self.open = false;
                }
                if ui.button("Confirm") {
                    self.confirmed = true;
                    self.open = false;
                }
                ui.end_overlay();
                if response.dismiss_requested {
                    self.open = false;
                }
            }
            ui.end_frame()
        }
    }

    fn dialog_names(tree: &A11yTree<A11yRole>) -> Vec<String> {
        tree.root
            .children
            .iter()
            .find(|n| n.role == A11yRole::Dialog)
            .map(|d| d.children.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn opening_a_dialog_focuses_its_first_focusable_widget_and_tab_cycles_inside_it() {
        let mut ui = ui();
        let mut app = DialogApp::new();
        let tree = app.frame(&mut ui, vec![], 0.0);
        assert!(dialog_names(&tree).is_empty());
        let open = ui.widgets()[1].rect.center();
        let tree = app.frame(&mut ui, click(open), 16.0);
        assert_eq!(
            dialog_names(&tree),
            vec!["Confirm?", "Note", "Cancel", "Confirm"]
        );
        assert_eq!(focused_label(&ui).as_deref(), Some("Note"));
        let mut seen = Vec::new();
        for i in 0..6 {
            app.frame(&mut ui, vec![key(KeyCode::Tab)], 32.0 + i as f64);
            seen.push(focused_label(&ui).unwrap());
        }
        assert_eq!(
            seen,
            vec!["Cancel", "Confirm", "Note", "Cancel", "Confirm", "Note"]
        );
        app.frame(&mut ui, vec![shift_tab()], 100.0);
        assert_eq!(focused_label(&ui).as_deref(), Some("Confirm"));
    }

    #[test]
    fn escape_dismisses_the_dialog_and_focus_returns_to_the_opener() {
        let mut ui = ui();
        let mut app = DialogApp::new();
        app.frame(&mut ui, vec![], 0.0);
        let open = ui.widgets()[1].rect.center();
        app.frame(&mut ui, click(open), 16.0);
        assert!(app.open);
        app.frame(&mut ui, vec![key(KeyCode::Escape)], 32.0);
        assert!(
            !app.open,
            "Escape asks to dismiss, and the app closed the dialog"
        );
        // The app closes the dialog after it was drawn, so the next frame is the first without it.
        let tree = app.frame(&mut ui, vec![], 48.0);
        assert!(dialog_names(&tree).is_empty());
        assert_eq!(focused_label(&ui).as_deref(), Some("Open dialog"));
    }

    #[test]
    fn the_scrim_takes_pointer_events_and_a_press_on_it_dismisses() {
        let mut ui = ui();
        let mut app = DialogApp::new();
        app.frame(&mut ui, vec![], 0.0);
        let open = ui.widgets()[1].rect.center();
        let other = ui.widgets()[2].rect.center();
        app.frame(&mut ui, click(open), 16.0);
        app.confirmed = true;
        // A click on the "Other button" under the scrim neither reaches it nor keeps the dialog open.
        app.frame(&mut ui, click(other), 32.0);
        assert!(app.confirmed, "the button under the scrim did not fire");
        assert!(!app.open, "the press on the scrim asked to dismiss");
    }

    #[test]
    fn keys_go_to_the_dialog_and_not_to_the_page_while_it_is_open() {
        let mut ui = ui();
        let mut app = DialogApp::new();
        app.frame(&mut ui, vec![], 0.0);
        let open = ui.widgets()[1].rect.center();
        app.frame(&mut ui, click(open), 16.0);
        // Focus is on Note. Typing lands in the dialog's text input.
        app.frame(
            &mut ui,
            vec![InputEvent::TextInput(wham_core::input::TextInputEvent {
                text: "hi".into(),
            })],
            32.0,
        );
        assert_eq!(app.note.text(), "hi");
        // Enter on the focused Confirm button fires it, and Enter never reached "Open dialog".
        app.frame(&mut ui, vec![key(KeyCode::Tab)], 48.0);
        app.frame(&mut ui, vec![key(KeyCode::Tab)], 64.0);
        assert_eq!(focused_label(&ui).as_deref(), Some("Confirm"));
        app.frame(&mut ui, vec![key(KeyCode::Enter)], 80.0);
        assert!(app.confirmed);
        assert!(!app.open);
    }

    #[test]
    fn a_dialog_draws_in_the_overlay_layer_above_the_page_widgets_after_it() {
        let mut ui = ui();
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        ui.button("Before");
        ui.begin_overlay(
            "Dialog",
            ui.centered_rect(200.0, 100.0),
            OverlayOptions::dialog(),
        );
        ui.label("Inside");
        ui.end_overlay();
        ui.button("After");
        ui.end_frame();
        assert!(!ui.batch().in_overlay());
        let mut batch = ui.take_batch();
        batch.emit_text_runs(|run| {
            vec![(
                Quad {
                    rect: run.rect,
                    uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                    color: run.color,
                    flags: 0,
                },
                Material::TextAtlas,
                run.clip,
            )]
        });
        // The last command drawn is the overlay's text, so the dialog text draws above the "After" button.
        let last = batch.commands.last().unwrap();
        let v = &batch.vertices[batch.indices[last.start as usize] as usize];
        let dialog = Rect::new(300.0, 250.0, 200.0, 100.0);
        assert!(
            dialog.contains(v.pos),
            "last draw {:?} is inside the dialog",
            v.pos
        );
    }

    #[test]
    fn a_popup_without_a_scrim_lets_the_page_see_clicks_outside_and_still_asks_to_dismiss() {
        let mut ui = ui();
        let mut open = true;
        let mut other_fired = false;
        let frame = |ui: &mut Ui, events: Vec<InputEvent>, open: &mut bool, fired: &mut bool| {
            ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
            if ui.button("Other") {
                *fired = true;
            }
            if *open {
                let r = ui.begin_overlay(
                    "Menu",
                    Rect::new(400.0, 100.0, 150.0, 80.0),
                    OverlayOptions::popup(),
                );
                ui.button("Item");
                ui.end_overlay();
                if r.dismiss_requested {
                    *open = false;
                }
            }
            ui.end_frame();
        };
        frame(&mut ui, vec![], &mut open, &mut other_fired);
        let other = ui.widgets()[0].rect.center();
        frame(&mut ui, click(other), &mut open, &mut other_fired);
        assert!(other_fired);
        assert!(!open);
    }

    // ----- Drag and drop -----------------------------------------------------------------------

    fn list_frame(ui: &mut Ui, events: Vec<InputEvent>, items: &[String]) -> Option<DragRequest> {
        ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
        let request = ui.sortable_list("Tasks", items);
        ui.end_frame();
        request
    }

    fn item_names(ui: &Ui) -> Vec<String> {
        ui.widgets()
            .iter()
            .filter(|w| w.kind == WidgetKind::DragItem)
            .map(|w| w.label.clone())
            .collect()
    }

    fn items() -> Vec<String> {
        vec!["A".into(), "B".into(), "C".into()]
    }

    #[test]
    fn a_pointer_drop_emits_a_reorder_request_and_the_items_stay_in_place() {
        let mut ui = ui();
        let items = items();
        assert!(list_frame(&mut ui, vec![], &items).is_none());
        let a = ui.widgets()[0].rect.center();
        let c = ui.widgets()[2].rect;
        let below_c = Vec2::new(c.center().x, c.y + c.h - 2.0);
        assert!(list_frame(&mut ui, vec![down(a)], &items).is_none());
        assert!(list_frame(&mut ui, vec![mv(Vec2::new(a.x, a.y + 20.0))], &items).is_none());
        assert_eq!(ui.dragged_item(), Some("A"));
        let request = list_frame(&mut ui, vec![mv(below_c), up(below_c)], &items);
        assert_eq!(
            request,
            Some(DragRequest::Reorder {
                list: "Tasks".into(),
                from: 0,
                to: 2
            })
        );
        // The list drew the items as given. The application has not confirmed, so nothing moved.
        assert_eq!(item_names(&ui), items);
        assert!(ui.dragged_item().is_none(), "the drag ended on release");
        // The next frame with the same items still shows them unmoved.
        assert!(list_frame(&mut ui, vec![], &items).is_none());
        assert_eq!(item_names(&ui), items);
    }

    #[test]
    fn a_release_outside_the_list_cancels_without_a_request() {
        let mut ui = ui();
        let items = items();
        list_frame(&mut ui, vec![], &items);
        let a = ui.widgets()[0].rect.center();
        list_frame(&mut ui, vec![down(a)], &items);
        list_frame(&mut ui, vec![mv(Vec2::new(a.x, a.y + 30.0))], &items);
        let far = Vec2::new(700.0, 590.0);
        assert!(list_frame(&mut ui, vec![mv(far), up(far)], &items).is_none());
        assert!(ui.dragged_item().is_none());
    }

    #[test]
    fn a_click_without_movement_focuses_the_item_and_does_not_drag() {
        let mut ui = ui();
        let items = items();
        list_frame(&mut ui, vec![], &items);
        let b = ui.widgets()[1].rect.center();
        list_frame(&mut ui, click(b), &items);
        assert_eq!(focused_label(&ui).as_deref(), Some("B"));
        assert!(ui.dragged_item().is_none());
    }

    #[test]
    fn keyboard_move_grabs_moves_the_proposal_and_drops_with_a_request() {
        let mut ui = ui();
        let items = items();
        list_frame(&mut ui, vec![], &items);
        let a = ui.widgets()[0].rect.center();
        list_frame(&mut ui, click(a), &items);
        list_frame(&mut ui, vec![key(KeyCode::Other("Space".into()))], &items);
        assert_eq!(ui.dragged_item(), Some("A"));
        let grabbed = &ui.widgets()[0];
        assert!(grabbed.state.selected);
        assert!(grabbed
            .value
            .as_deref()
            .unwrap()
            .starts_with("Grabbed. Position 1 of 3"));
        list_frame(&mut ui, vec![key(KeyCode::ArrowDown)], &items);
        list_frame(&mut ui, vec![key(KeyCode::ArrowDown)], &items);
        assert!(ui.widgets()[0]
            .value
            .as_deref()
            .unwrap()
            .starts_with("Grabbed. Position 3 of 3"));
        // The proposal moved. The item did not.
        assert_eq!(item_names(&ui), items);
        let request = list_frame(&mut ui, vec![key(KeyCode::Enter)], &items);
        assert_eq!(
            request,
            Some(DragRequest::Reorder {
                list: "Tasks".into(),
                from: 0,
                to: 2
            })
        );
        assert_eq!(item_names(&ui), items);
        assert!(ui.dragged_item().is_none());
    }

    #[test]
    fn escape_cancels_a_keyboard_grab() {
        let mut ui = ui();
        let items = items();
        list_frame(&mut ui, vec![], &items);
        let a = ui.widgets()[0].rect.center();
        list_frame(&mut ui, click(a), &items);
        list_frame(&mut ui, vec![key(KeyCode::Enter)], &items);
        assert_eq!(ui.dragged_item(), Some("A"));
        list_frame(&mut ui, vec![key(KeyCode::ArrowDown)], &items);
        assert!(list_frame(&mut ui, vec![key(KeyCode::Escape)], &items).is_none());
        assert!(ui.dragged_item().is_none());
        assert!(!ui.widgets()[0].state.selected);
    }

    #[test]
    fn a_grabbed_item_drops_into_a_focused_drop_zone_on_enter() {
        let mut ui = ui();
        let items = items();
        let frame = |ui: &mut Ui, events: Vec<InputEvent>| {
            ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
            let a = ui.sortable_list("Tasks", &items);
            let b = ui.drop_zone("Archive", 60.0);
            ui.end_frame();
            a.or(b)
        };
        frame(&mut ui, vec![]);
        let b = ui.widgets()[1].rect.center();
        frame(&mut ui, click(b));
        frame(&mut ui, vec![key(KeyCode::Other("Space".into()))]);
        // Tab moves focus to C, then to the drop zone. The grab stays on B.
        frame(&mut ui, vec![key(KeyCode::Tab)]);
        frame(&mut ui, vec![key(KeyCode::Tab)]);
        assert_eq!(focused_label(&ui).as_deref(), Some("Archive"));
        assert_eq!(ui.dragged_item(), Some("B"));
        let request = frame(&mut ui, vec![key(KeyCode::Enter)]);
        assert_eq!(
            request,
            Some(DragRequest::MoveTo {
                item: "B".into(),
                from_list: "Tasks".into(),
                from_index: 1,
                zone: "Archive".into()
            })
        );
        assert_eq!(item_names(&ui), items);
    }

    #[test]
    fn a_pointer_drop_on_a_drop_zone_emits_a_move_request() {
        let mut ui = ui();
        let items = items();
        let frame = |ui: &mut Ui, events: Vec<InputEvent>| {
            ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
            let a = ui.sortable_list("Tasks", &items);
            let b = ui.drop_zone("Archive", 60.0);
            ui.end_frame();
            a.or(b)
        };
        frame(&mut ui, vec![]);
        let c = ui.widgets()[2].rect.center();
        let zone = ui.widgets()[3].rect.center();
        frame(&mut ui, vec![down(c)]);
        frame(&mut ui, vec![mv(Vec2::new(c.x, c.y + 10.0))]);
        let request = frame(&mut ui, vec![mv(zone), up(zone)]);
        assert_eq!(
            request,
            Some(DragRequest::MoveTo {
                item: "C".into(),
                from_list: "Tasks".into(),
                from_index: 2,
                zone: "Archive".into()
            })
        );
    }

    #[test]
    fn the_list_and_its_items_expose_roles() {
        let mut ui = ui();
        let items = items();
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        ui.sortable_list("Tasks", &items);
        ui.drop_zone("Archive", 40.0);
        let tree = ui.end_frame();
        let list = &tree.root.children[0];
        assert_eq!(list.role, A11yRole::List);
        assert_eq!(list.name, "Tasks");
        assert_eq!(
            list.children.iter().map(|c| c.role).collect::<Vec<_>>(),
            vec![A11yRole::ListItem; 3]
        );
        assert_eq!(tree.root.children[1].role, A11yRole::Group);
    }

    // ----- Collapsible and regions -------------------------------------------------------------

    #[test]
    fn a_collapsible_toggles_on_click_and_on_keyboard_and_nests_its_body() {
        let mut ui = ui();
        let mut expanded = true;
        let frame = |ui: &mut Ui, events: Vec<InputEvent>, expanded: &mut bool| {
            ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
            if ui.begin_collapsible("Details", expanded) {
                ui.button("Inner");
            }
            ui.end_collapsible();
            ui.button("Outer");
            ui.end_frame()
        };
        let tree = frame(&mut ui, vec![], &mut expanded);
        assert_eq!(tree.root.children.len(), 3, "header, region, outer");
        assert_eq!(tree.root.children[0].role, A11yRole::Button);
        assert!(tree.root.children[0].state.expanded);
        assert_eq!(tree.root.children[1].role, A11yRole::Region);
        assert_eq!(tree.root.children[1].children[0].name, "Inner");
        let header = ui.widgets()[0].rect.center();
        let tree = frame(&mut ui, click(header), &mut expanded);
        assert!(!expanded);
        assert_eq!(tree.root.children.len(), 2, "header and outer");
        assert!(!tree.root.children[0].state.expanded);
        frame(
            &mut ui,
            vec![key(KeyCode::Other("Space".into()))],
            &mut expanded,
        );
        assert!(expanded);
        frame(&mut ui, vec![key(KeyCode::Enter)], &mut expanded);
        assert!(!expanded);
    }

    #[test]
    fn regions_lay_out_side_by_side_with_landmark_roles_and_their_own_scroll() {
        let mut ui = ui();
        let frame = |ui: &mut Ui, events: Vec<InputEvent>| {
            ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
            ui.begin_top_bar("Top", 48.0);
            ui.label("Title");
            ui.end_top_bar();
            let h = ui.remaining_height();
            ui.begin_sidebar_layout("Shell", 200.0, h, RegionRole::Navigation);
            ui.button("Nav 1");
            ui.begin_sidebar_main();
            for i in 0..30 {
                ui.label(&format!("Row {}", i));
            }
            ui.end_sidebar_layout();
            ui.end_frame()
        };
        let tree = frame(&mut ui, vec![]);
        let roles: Vec<A11yRole> = tree.root.children.iter().map(|c| c.role).collect();
        assert_eq!(
            roles,
            vec![A11yRole::Banner, A11yRole::Navigation, A11yRole::Main]
        );
        let nav = &tree.root.children[1];
        let main = &tree.root.children[2];
        assert!(
            nav.bounds.x + nav.bounds.w <= main.bounds.x,
            "sidebar left of main"
        );
        assert_eq!(nav.bounds.y, main.bounds.y);
        assert!(
            main.bounds.y >= 48.0 + 24.0,
            "main starts below the top bar"
        );
        let row0_before = main.children[0].bounds.y;
        // The wheel over the main region scrolls it alone.
        let inside_main = main.bounds.center();
        let tree = frame(
            &mut ui,
            vec![InputEvent::PointerWheel {
                pos: inside_main,
                delta: Vec2::new(0.0, 100.0),
                modifiers: Modifiers::default(),
            }],
        );
        let tree = {
            let _ = tree;
            frame(&mut ui, vec![])
        };
        let main = &tree.root.children[2];
        let nav = &tree.root.children[1];
        assert!(
            main.children[0].bounds.y < row0_before,
            "main content moved up"
        );
        assert_eq!(nav.children[0].name, "Nav 1");
        assert!(
            nav.children[0].bounds.y > nav.bounds.y,
            "the sidebar did not scroll"
        );
    }

    #[test]
    fn columns_split_the_width_by_weight() {
        let mut ui = ui();
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        ui.begin_columns("Cols", &[1.0, 2.0], 200.0);
        ui.next_column();
        ui.label("Left");
        ui.next_column();
        ui.label("Right");
        assert!(ui.next_column().is_none());
        ui.end_columns();
        let tree = ui.end_frame();
        let left = &tree.root.children[0];
        let right = &tree.root.children[1];
        assert_eq!(left.role, A11yRole::Region);
        assert_eq!(left.children[0].name, "Left");
        assert_eq!(right.children[0].name, "Right");
        assert!((right.bounds.w / left.bounds.w - 2.0).abs() < 0.01);
    }

    #[test]
    fn the_split_separator_moves_with_the_arrow_keys_and_the_pointer() {
        let mut ui = ui();
        let mut ratio = 0.5;
        let frame = |ui: &mut Ui, events: Vec<InputEvent>, ratio: &mut f32| {
            ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
            ui.begin_split("View", ratio, 300.0);
            ui.label("Left");
            ui.split_second();
            ui.label("Right");
            ui.end_split();
            ui.end_frame()
        };
        let tree = frame(&mut ui, vec![], &mut ratio);
        assert_eq!(tree.root.children[0].role, A11yRole::Separator);
        let sep = ui.widgets()[0].rect.center();
        frame(&mut ui, vec![down(sep)], &mut ratio);
        frame(
            &mut ui,
            vec![mv(Vec2::new(sep.x + 100.0, sep.y))],
            &mut ratio,
        );
        assert!(ratio > 0.6, "dragging right grew the first pane: {}", ratio);
        frame(
            &mut ui,
            vec![up(Vec2::new(sep.x + 100.0, sep.y))],
            &mut ratio,
        );
        let before = ratio;
        frame(&mut ui, vec![key(KeyCode::ArrowLeft)], &mut ratio);
        assert!(ratio < before);
    }
}

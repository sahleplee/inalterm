//! inal-panes: a tree of split panes, each with tabs, generic over its items.
//!
//! - Splits in four directions; closing a pane collapses the tree. Panes are laid out by a custom element
//!   ([`element`]), so a new pane grows out of the divider on a spring and a closed one folds away, while the item
//!   inside is laid out once at its final size and only revealed (a terminal is not resized on every frame).
//! - Dividers are dragged to resize (double-click evens that split). Focus moves by geometry.
//! - The active pane wears an accent rim that glides to the next active pane; the others dim a little. A pane can be
//!   zoomed to fill the group and back.
//! - Each pane has a tab bar: a pill glides under the active tab, tabs grow in and fold out, drag a tab to reorder it,
//!   onto another pane's tabs to move it, or onto a pane's edge to split there.
//! - The layout saves to and loads from [`SerializedLayout`].

mod element;
mod geom;
mod serial;
mod tree;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Once;
use std::time::Instant;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use inal_ui::Theme;
use inal_ui::icons::{IconName, icon};
use inal_ui::look::Palette;
use inal_ui::motion::{Clock, Motion, Spring, springs};
use inal_ui::t;
use inal_ui::widgets::icon_button;

pub use geom::Zone;
pub use serial::{SerializedLayout, SerializedNode};
pub use tree::{Axis, PaneId};

use element::{Chrome, Geometry, PaneChild, PaneLayoutElement};
use geom::{TAB_MAX, TAB_MIN, fit, insert_index, zone, zone_rect};
use tree::{DividerKey, Rect, Tree, neighbor};

/// Something a pane shows in a tab (a terminal, the settings page). The app wraps its views into this.
pub trait PaneItem: 'static {
    fn view(&self) -> AnyView;
    fn title(&self, cx: &App) -> SharedString;
    /// An icon path from the asset source (`IconName::path()`), `None` for no icon.
    fn icon(&self, cx: &App) -> Option<SharedString>;
    fn focus_handle(&self, cx: &App) -> FocusHandle;
    /// Whether closing it needs no question (a terminal with a running program may say no).
    fn can_close(&self, _cx: &App) -> bool {
        true
    }
    /// What to save for this item in a [`SerializedLayout`] so the app can make it again; `None` leaves it out.
    fn persist_id(&self, _cx: &App) -> Option<String> {
        None
    }
    /// A mark in place of the tab's icon (a program working, waiting, done, or a bell not seen yet).
    fn badge(&self, _cx: &App) -> Option<TabBadge> {
        None
    }
    /// Optional user colour tag shown as a small dot on the tab.
    fn color(&self, _cx: &App) -> Option<Hsla> {
        None
    }
}

/// Claude's own colour, for Claude Code's star.
const CLAUDE: Hsla = Hsla { h: 15.0 / 360.0, s: 0.63, l: 0.59, a: 1.0 };

/// What a tab's mark shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TabBadge {
    /// A spinner; with a progress (0..=100), an arc that fills.
    Working(Option<u8>),
    /// Claude Code at work: its own star, `glyph` being the frame to show, in Claude's colour.
    Sparkle(&'static str),
    /// An accent dot: the program waits for the user.
    Waiting,
    /// A check, at `opacity` (it fades once seen).
    Done(f32),
    /// A red dot, at `opacity`.
    Error(f32),
    /// A dot that pulses once, `since` then.
    Attention(std::time::Instant),
}

impl TabBadge {
    /// Whether it moves by itself (and needs frames).
    fn animating(&self) -> bool {
        match self {
            TabBadge::Working(None) => true,
            TabBadge::Done(o) | TabBadge::Error(o) => *o < 1.0,
            TabBadge::Attention(since) => since.elapsed().as_secs_f32() < PULSE,
            _ => false,
        }
    }

    fn element(self, accent: Hsla, danger: Hsla, success: Hsla, muted: Hsla) -> AnyElement {
        let slot = || div().size(px(14.)).flex_none().flex().items_center().justify_center();
        match self {
            TabBadge::Working(progress) => {
                // Use f64 before taking `.fract()` — UNIX epoch seconds (~1.8e9) overflow f32 precision (~1.6e7),
                // which would otherwise freeze `turn.fract()` at 0.0 for 128 seconds at a time.
                let turn = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| (d.as_secs_f64() * 1.25).fract() as f32)
                    .unwrap_or(0.0);
                slot()
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |b, _, window, _| {
                                let c = b.center();
                                let r = px(5.0);
                                let (start, sweep) = match progress {
                                    Some(p) => (-std::f32::consts::FRAC_PI_2, (p.min(100) as f32 / 100.0).max(0.04) * std::f32::consts::TAU),
                                    None => (turn * std::f32::consts::TAU, std::f32::consts::TAU * 0.7),
                                };
                                // the track, then the arc
                                if progress.is_some() {
                                    window.paint_path(arc(c, r, 0.0, std::f32::consts::TAU), Hsla { a: 0.25, ..muted });
                                }
                                window.paint_path(arc(c, r, start, sweep), accent);
                            },
                        )
                        .size(px(14.)),
                    )
                    .into_any_element()
            }
            TabBadge::Sparkle(glyph) => slot()
                .child(div().text_size(px(13.)).line_height(px(14.)).font_weight(FontWeight::BOLD).text_color(CLAUDE).child(glyph))
                .into_any_element(),
            TabBadge::Waiting => slot()
                .child(
                    div()
                        .size(px(12.))
                        .rounded_full()
                        .bg(Hsla { a: 0.22, ..accent })
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().size(px(6.)).rounded_full().bg(accent)),
                )
                .into_any_element(),
            TabBadge::Done(o) => slot().opacity(o.clamp(0.0, 1.0)).child(icon(IconName::Check, px(13.), success)).into_any_element(),
            TabBadge::Error(o) => slot().opacity(o.clamp(0.0, 1.0)).child(div().size(px(7.)).rounded_full().bg(danger)).into_any_element(),
            TabBadge::Attention(since) => {
                // one pulse: the dot swells and settles
                let t = (since.elapsed().as_secs_f32() / PULSE).min(1.0);
                let swell = (t * std::f32::consts::PI).sin();
                let d = 7.0 + 4.0 * swell;
                slot()
                    .child(div().size(px(d)).rounded_full().bg(Hsla { a: 1.0 - 0.35 * swell, ..accent }))
                    .into_any_element()
            }
        }
    }
}

/// The finished check's colour.
const DONE_GREEN: Hsla = Hsla { h: 145.0 / 360.0, s: 0.55, l: 0.52, a: 1.0 };

/// The attention dot's one pulse, in seconds.
const PULSE: f32 = 0.6;

/// A stroked arc of radius `r` around `c`, from `start` sweeping `sweep` radians (clockwise on screen).
fn arc(c: Point<Pixels>, r: Pixels, start: f32, sweep: f32) -> Path<Pixels> {
    let mut b = PathBuilder::stroke(px(1.6));
    let steps = ((sweep.abs() / 0.25).ceil() as usize).max(2);
    for i in 0..=steps {
        let a = start + sweep * i as f32 / steps as f32;
        let p = point(c.x + r * a.cos(), c.y + r * a.sin());
        if i == 0 {
            b.move_to(p);
        } else {
            b.line_to(p);
        }
    }
    b.build().unwrap_or_else(|_| Path::new(c))
}

/// An item's id within its `PaneGroup`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ItemId(u64);

impl ItemId {
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SplitDirection {
    Left,
    Right,
    Up,
    Down,
}

impl SplitDirection {
    pub fn is_horizontal(self) -> bool {
        matches!(self, SplitDirection::Left | SplitDirection::Right)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaneGroupEvent {
    /// Another item (or pane) became the active one.
    ActiveItemChanged,
    /// The last item was closed.
    Empty,
    /// A double-click on a tab bar's empty part or its "+": the app makes a new tab (`add_tab` puts it in that pane,
    /// which is now the active one).
    NewTabRequested { pane: PaneId },
    /// The "+" button's dropdown arrow: the app shows its new-tab menu (shells) at `position` (window coordinates).
    NewTabMenu { pane: PaneId, position: Point<Pixels> },
    /// Right-click on a tab: the app shows a context menu for `item` in `pane` at `position` (window coordinates).
    TabContextMenu { pane: PaneId, item: ItemId, position: Point<Pixels> },
    /// Double-click on a tab: the app opens a rename input for `item` in `pane`.
    TabRenameRequested { pane: PaneId, item: ItemId },
    /// An item whose `can_close` said no was asked to close. The app asks the user, then calls
    /// `close_item(pane, item, true, ..)`.
    CloseRequested { pane: PaneId, item: ItemId },
    /// Splits, sizes or tab order changed (save the layout if you keep it).
    LayoutChanged,
}

/// The tab being dragged (gpui's drag value).
#[derive(Clone)]
pub struct DraggedTab {
    group: EntityId,
    pane: PaneId,
    item: ItemId,
    title: SharedString,
    icon: Option<SharedString>,
    width: f32,
}

// sizes, in pixels
const BAR_H: f32 = 34.0;
const TAB_H: f32 = 26.0;
const TAB_TOP: f32 = 4.0;
const TAB_GAP: f32 = 2.0;
const BAR_PAD: f32 = 6.0;
const BTN: f32 = 24.0;
const GAP: f32 = 4.0;
const MIN_PANE: f32 = 96.0;
const LABEL: f32 = 12.0;

// springs
const PILL: Spring = Spring::new(30.0, 0.8);
const RIM: Spring = Spring::new(24.0, 0.86);
const ZOOM: Spring = Spring::new(21.0, 0.9);

static TURKISH: &[(&str, &str)] = &[
    ("New tab options", "Yeni sekme seçenekleri"),
    ("Maximize pane", "Bölmeyi büyüt"),
    ("Restore pane", "Bölmeyi geri al"),
];

/// Adds this crate's Turkish texts (`PaneGroup::new` calls it too).
pub fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| inal_ui::i18n::add_turkish(TURKISH));
}

struct Tab {
    id: ItemId,
    /// `None` while the tab folds away after closing (the item is already gone).
    item: Option<Box<dyn PaneItem>>,
    title: SharedString,
    icon: Option<SharedString>,
    badge: Option<TabBadge>,
    color: Option<Hsla>,
    /// Width in the bar at the last render (a closing tab folds from it).
    fit_w: f32,
    /// Offset after a reorder, springing back to 0.
    slide: Motion,
    /// 0..1: how much of its width the tab takes (grows in, folds out).
    grow: Motion,
}

impl Tab {
    fn new(id: ItemId, item: Box<dyn PaneItem>, now: f64, animate: bool, cx: &App) -> Self {
        let mut grow = Motion::at(springs::LIVELY, if animate { 0.0 } else { 1.0 });
        grow.set_target(1.0, now, animate);
        Tab {
            id,
            title: item.title(cx),
            icon: item.icon(cx),
            badge: None,
            color: item.color(cx),
            item: Some(item),
            fit_w: 0.0,
            slide: Motion::at(springs::SNAPPY, 0.0),
            grow,
        }
    }

    fn live(&self) -> bool {
        self.item.is_some()
    }
}

struct Pane {
    id: PaneId,
    tabs: Vec<Tab>,
    active: Option<ItemId>,
    pill_x: Motion,
    pill_w: Motion,
    pill_set: bool,
    scroll: Motion,
    dim: Motion,
    closing: bool,
    /// The settled x and width of each tab (same order as `tabs`, 0 wide for closing ones), from the last render.
    xs: Vec<f32>,
    ws: Vec<f32>,
}

impl Pane {
    fn new(id: PaneId, tab: Tab) -> Self {
        let active = Some(tab.id);
        Pane {
            id,
            tabs: vec![tab],
            active,
            pill_x: Motion::at(PILL, 0.0),
            pill_w: Motion::at(PILL, 0.0),
            pill_set: false,
            scroll: Motion::at(springs::SMOOTH, 0.0),
            dim: Motion::at(springs::SMOOTH, 0.0),
            closing: false,
            xs: Vec::new(),
            ws: Vec::new(),
        }
    }

    fn live_count(&self) -> usize {
        self.tabs.iter().filter(|t| t.live()).count()
    }

    fn pos(&self, id: ItemId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn active_tab(&self) -> Option<&Tab> {
        let id = self.active?;
        self.tabs.iter().find(|t| t.id == id && t.live())
    }

    /// The live tab to show after the one at `pos` goes: the next one, else the previous.
    fn successor(&self, pos: usize) -> Option<ItemId> {
        self.tabs[pos + 1..]
            .iter()
            .find(|t| t.live())
            .or_else(|| self.tabs[..pos].iter().rev().find(|t| t.live()))
            .map(|t| t.id)
    }

    fn animating(&self, now: f64) -> bool {
        self.pill_x.running(now)
            || self.pill_w.running(now)
            || self.scroll.running(now)
            || self.dim.running(now)
            || self.tabs.iter().any(|t| t.slide.running(now) || t.grow.running(now) || !t.live())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DropKind {
    /// Into the tab bar before the tab at this position.
    Tabs(usize),
    Zone(Zone),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DropTarget {
    pane: PaneId,
    kind: DropKind,
}

/// A divider being dragged.
#[derive(Clone, Debug)]
pub(crate) struct DividerDrag {
    pub key: DividerKey,
    pub axis: Axis,
    pub span: (f32, f32),
}

pub struct PaneGroup {
    /// Repaints a working tab's spinner a few times a second (not every frame).
    badge_tick: Option<Task<()>>,
    tree: Tree,
    /// Every pane in the tree, closing ones too.
    panes: Vec<Pane>,
    active: PaneId,
    next_id: u64,
    clock: Clock,
    geom: Rc<RefCell<Geometry>>,
    zoomed: Option<PaneId>,
    /// The pane drawn zoomed, kept while it zooms back.
    zoom_pane: Option<PaneId>,
    zoom: Motion,
    /// The rim's offset from the active pane's rect (x, y, w, h), springing to 0 after a focus change.
    rim: [Motion; 4],
    rim_alpha: Motion,
    drop: Option<DropTarget>,
    overlay: [Motion; 4],
    overlay_alpha: Motion,
    dragging: Option<ItemId>,
    divider_drag: Option<DividerDrag>,
    hover_divider: Option<DividerKey>,
    glow_key: Option<DividerKey>,
    glow: Motion,
    hide_single_tab_bar: bool,
    widths: HashMap<SharedString, f32>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<PaneGroupEvent> for PaneGroup {}

impl PaneGroup {
    fn empty(cx: &mut Context<Self>) -> Self {
        init();
        let subs = vec![cx.observe_global::<Theme>(|this: &mut Self, cx| {
            this.widths.clear();
            cx.notify()
        })];
        let m = |s| Motion::at(s, 0.0);
        PaneGroup {
            tree: Tree::new(PaneId(0)),
            panes: Vec::new(),
            active: PaneId(0),
            next_id: 1,
            clock: Clock::new(),
            geom: Rc::new(RefCell::new(Geometry::default())),
            zoomed: None,
            zoom_pane: None,
            zoom: m(ZOOM),
            rim: [m(RIM), m(RIM), m(RIM), m(RIM)],
            rim_alpha: m(springs::SMOOTH),
            drop: None,
            overlay: [m(springs::SNAPPY), m(springs::SNAPPY), m(springs::SNAPPY), m(springs::SNAPPY)],
            overlay_alpha: m(springs::SNAPPY),
            dragging: None,
            divider_drag: None,
            hover_divider: None,
            glow_key: None,
            glow: m(springs::SNAPPY),
            hide_single_tab_bar: false,
            badge_tick: None,
            widths: HashMap::new(),
            _subs: subs,
        }
    }

    pub fn new(first: Box<dyn PaneItem>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::empty(cx);
        let pane = this.new_pane_id();
        let item = this.new_item_id();
        this.tree = Tree::new(pane);
        this.panes.push(Pane::new(pane, Tab::new(item, first, 0.0, false, cx)));
        this.active = pane;
        this.focus_active(window, cx);
        this
    }

    /// Makes a group from a saved layout. `make` turns a saved item id into an item (or `None` to skip it); panes left
    /// without items vanish. `None` when nothing could be made.
    pub fn from_layout(
        layout: &SerializedLayout,
        mut make: impl FnMut(&str, &mut Window, &mut App) -> Option<Box<dyn PaneItem>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Self> {
        let mut this = Self::empty(cx);
        let mut made: Vec<Pane> = Vec::new();
        let mut ids = (this.next_id, 1u64);
        let tree = serial::load(&layout.root, &mut |node| {
            let SerializedNode::Pane { active, items } = node else { return None };
            let mut tabs = Vec::new();
            let mut active_id = None;
            for (i, key) in items.iter().enumerate() {
                if let Some(item) = make(key, window, cx) {
                    let id = ItemId(ids.1);
                    ids.1 += 1;
                    if i == *active || active_id.is_none() {
                        active_id = Some(id);
                    }
                    tabs.push(Tab::new(id, item, 0.0, false, cx));
                }
            }
            if tabs.is_empty() {
                return None;
            }
            let pid = PaneId(ids.0);
            ids.0 += 1;
            let mut pane = Pane::new(pid, tabs.remove(0));
            pane.tabs.extend(tabs);
            pane.active = active_id;
            made.push(pane);
            Some(pid)
        })?;
        this.next_id = ids.0.max(ids.1) + 1;
        this.panes = made;
        let leaves = tree.leaves();
        this.active = leaves.get(layout.active).or(leaves.first()).copied()?;
        this.tree = tree;
        this.focus_active(window, cx);
        Some(this)
    }

    /// The layout as it can be saved; items give their ids through `PaneItem::persist_id`.
    pub fn serialize(&self, cx: &App) -> SerializedLayout {
        let root = serial::save(&self.tree, &mut |id| {
            let mut items = Vec::new();
            let mut active = 0;
            if let Some(p) = self.pane(id) {
                for t in p.tabs.iter().filter(|t| t.live()) {
                    if let Some(key) = t.item.as_ref().and_then(|i| i.persist_id(cx)) {
                        if Some(t.id) == p.active {
                            active = items.len();
                        }
                        items.push(key);
                    }
                }
            }
            SerializedNode::Pane { active, items }
        });
        let active = self.tree.leaves().iter().position(|p| *p == self.active).unwrap_or(0);
        SerializedLayout { active, root }
    }

    /// Splits the active pane, putting `item` in a new pane on the `dir` side, and focuses it.
    pub fn split(&mut self, dir: SplitDirection, item: Box<dyn PaneItem>, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.active;
        self.split_pane(pane, dir, item, window, cx);
    }

    /// Splits `pane`, putting `item` in a new pane on the `dir` side, and focuses it.
    pub fn split_pane(
        &mut self,
        pane: PaneId,
        dir: SplitDirection,
        item: Box<dyn PaneItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = self.now();
        let animate = Theme::get(cx).animate();
        let item_id = self.new_item_id();
        let tab = Tab::new(item_id, item, now, false, cx);
        self.split_with(pane, dir, tab, now, animate, window, cx);
    }

    /// Adds `item` as a new tab of the active pane and focuses it.
    pub fn add_tab(&mut self, item: Box<dyn PaneItem>, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.active;
        self.add_tab_to(pane, item, window, cx);
    }

    /// Adds `item` as the last tab of `pane` (the active pane if `pane` is gone) and focuses it.
    pub fn add_tab_to(&mut self, pane: PaneId, item: Box<dyn PaneItem>, window: &mut Window, cx: &mut Context<Self>) {
        let now = self.now();
        let animate = Theme::get(cx).animate();
        let pane = if self.live_pane(pane) { pane } else { self.active };
        let id = self.new_item_id();
        let tab = Tab::new(id, item, now, animate, cx);
        let Some(p) = self.pane_mut(pane) else { return };
        p.tabs.push(tab);
        p.active = Some(id);
        self.set_active_pane(pane, now, animate);
        self.focus_active(window, cx);
        self.changed(cx);
    }

    /// Closes the active tab; an empty pane goes away. Emits `Empty` after the last one, `CloseRequested` when the
    /// item would rather not close.
    pub fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.active;
        if let Some(item) = self.pane(pane).and_then(|p| p.active_tab()).map(|t| t.id) {
            self.close_item(pane, item, false, window, cx);
        }
    }

    /// Closes one tab. Without `force`, an item whose `can_close` says no is not closed: `CloseRequested` goes out.
    pub fn close_item(&mut self, pane: PaneId, item: ItemId, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        let now = self.now();
        let animate = Theme::get(cx).animate();
        let Some(p) = self.pane(pane) else { return };
        let Some(pos) = p.pos(item) else { return };
        let Some(it) = p.tabs[pos].item.as_ref() else { return };
        if !force && !it.can_close(cx) {
            cx.emit(PaneGroupEvent::CloseRequested { pane, item });
            return;
        }
        if p.live_count() > 1 {
            let p = self.pane_mut(pane).unwrap();
            fold_tab(p, pos, now, animate);
            if pane == self.active {
                self.focus_active(window, cx);
            }
            self.changed(cx);
            cx.emit(PaneGroupEvent::LayoutChanged);
            return;
        }
        // the pane's last tab: the pane goes
        if self.tree.leaves().len() <= 1 {
            let p = self.pane_mut(pane).unwrap();
            p.tabs.remove(pos);
            p.active = None;
            cx.emit(PaneGroupEvent::Empty);
            cx.notify();
            return;
        }
        self.remove_pane(pane, now, animate, window, cx);
    }

    /// Closes a whole pane. Without `force`, stops at the first item that would rather not close
    /// (`CloseRequested`).
    pub fn close_pane(&mut self, pane: PaneId, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.pane(pane) else { return };
        if !force && let Some(t) = p.tabs.iter().find(|t| t.item.as_ref().is_some_and(|i| !i.can_close(cx))) {
            cx.emit(PaneGroupEvent::CloseRequested { pane, item: t.id });
            return;
        }
        let now = self.now();
        let animate = Theme::get(cx).animate();
        if self.tree.leaves().len() <= 1 {
            if let Some(p) = self.pane_mut(pane) {
                p.tabs.clear();
                p.active = None;
            }
            cx.emit(PaneGroupEvent::Empty);
            cx.notify();
            return;
        }
        self.remove_pane(pane, now, animate, window, cx);
    }

    /// Closes the active pane (see `close_pane`).
    pub fn close_active_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.active;
        self.close_pane(pane, false, window, cx);
    }

    /// Closes every live tab in `pane` except `keep`.
    pub fn close_other_items(&mut self, pane: PaneId, keep: ItemId, window: &mut Window, cx: &mut Context<Self>) {
        let to_close: Vec<ItemId> = self
            .pane(pane)
            .map(|p| p.tabs.iter().filter(|t| t.live() && t.id != keep).map(|t| t.id).collect())
            .unwrap_or_default();
        for item in to_close {
            self.close_item(pane, item, false, window, cx);
        }
    }

    /// Closes every live tab to the right of `anchor` in `pane`.
    pub fn close_items_right_of(&mut self, pane: PaneId, anchor: ItemId, window: &mut Window, cx: &mut Context<Self>) {
        let to_close: Vec<ItemId> = self
            .pane(pane)
            .and_then(|p| {
                let pos = p.tabs.iter().position(|t| t.id == anchor)?;
                Some(p.tabs[pos + 1..].iter().filter(|t| t.live()).map(|t| t.id).collect())
            })
            .unwrap_or_default();
        for item in to_close {
            self.close_item(pane, item, false, window, cx);
        }
    }

    /// Moves the focus to the neighbouring pane in `dir` (by where the panes are on screen).
    /// Moves to the pane in direction `dir`. False when there is none that way (the key can go to the terminal).
    pub fn focus_direction(&mut self, dir: SplitDirection, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let now = self.now();
        let bounds = self.geom.borrow().bounds.unwrap_or(Rect::new(0.0, 0.0, 1200.0, 800.0));
        let rects = self.tree.layout(bounds, now, GAP).targets();
        match neighbor(&rects, self.active, dir) {
            Some(next) => {
                self.activate_pane(next, window, cx);
                true
            }
            None => false,
        }
    }

    /// Makes `pane` the active one and focuses its active item.
    pub fn activate_pane(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        if pane == self.active || !self.live_pane(pane) {
            return;
        }
        let now = self.now();
        let animate = Theme::get(cx).animate();
        self.set_active_pane(pane, now, animate);
        self.focus_active(window, cx);
        self.changed(cx);
    }

    /// Shows the tab at `index` (among the live tabs) of the active pane.
    pub fn activate_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.active;
        let Some(id) = self.pane(pane).and_then(|p| p.tabs.iter().filter(|t| t.live()).nth(index)).map(|t| t.id) else {
            return;
        };
        self.select_tab(pane, id, window, cx);
    }

    /// The next tab of the active pane (wraps).
    pub fn activate_next_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_tab(1, window, cx);
    }

    /// The previous tab of the active pane (wraps).
    pub fn activate_prev_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_tab(-1, window, cx);
    }

    /// Moves the active tab `by` places within its pane (negative: left).
    pub fn move_active_tab(&mut self, by: isize, cx: &mut Context<Self>) {
        let now = self.now();
        let pane = self.active;
        let Some(p) = self.pane_mut(pane) else { return };
        let Some(id) = p.active else { return };
        let live: Vec<ItemId> = p.tabs.iter().filter(|t| t.live()).map(|t| t.id).collect();
        let Some(at) = live.iter().position(|i| *i == id) else { return };
        let to = (at as isize + by).clamp(0, live.len() as isize - 1) as usize;
        if to != at {
            reorder(p, id, to, now);
            cx.emit(PaneGroupEvent::LayoutChanged);
            cx.notify();
        }
    }

    /// Zooms the active pane to fill the group, or back.
    pub fn toggle_zoom(&mut self, cx: &mut Context<Self>) {
        let now = self.now();
        let animate = Theme::get(cx).animate();
        if self.zoomed.is_some() {
            self.unzoom(now, animate);
        } else if self.tree.leaves().len() > 1 {
            self.zoomed = Some(self.active);
            self.zoom_pane = Some(self.active);
            self.zoom.set_target(1.0, now, animate);
        }
        cx.notify();
    }

    pub fn is_zoomed(&self) -> bool {
        self.zoomed.is_some()
    }

    /// Gives every split even shares.
    pub fn equalize(&mut self, cx: &mut Context<Self>) {
        let now = self.now();
        self.tree.equalize(now, Theme::get(cx).animate());
        cx.emit(PaneGroupEvent::LayoutChanged);
        cx.notify();
    }

    /// Hides the tab bar of panes that have a single tab (the app's setting; shown by default).
    pub fn set_hide_single_tab_bar(&mut self, hide: bool, cx: &mut Context<Self>) {
        if self.hide_single_tab_bar != hide {
            self.hide_single_tab_bar = hide;
            cx.notify();
        }
    }

    pub fn active_item(&self) -> Option<&dyn PaneItem> {
        self.pane(self.active)?.active_tab()?.item.as_deref()
    }

    pub fn active_item_id(&self) -> Option<ItemId> {
        self.pane(self.active)?.active_tab().map(|t| t.id)
    }

    pub fn active_pane(&self) -> PaneId {
        self.active
    }

    /// The live panes in reading order.
    pub fn panes(&self) -> Vec<PaneId> {
        self.tree.leaves()
    }

    /// Every item, pane by pane.
    pub fn items(&self) -> impl Iterator<Item = &dyn PaneItem> {
        self.panes.iter().filter(|p| !p.closing).flat_map(|p| p.tabs.iter().filter_map(|t| t.item.as_deref()))
    }

    /// The items of one pane with their ids, in tab order.
    pub fn pane_items(&self, pane: PaneId) -> Vec<(ItemId, &dyn PaneItem)> {
        self.pane(pane).map(|p| p.tabs.iter().filter_map(|t| Some((t.id, t.item.as_deref()?))).collect()).unwrap_or_default()
    }

    // ---- inside ----

    fn now(&mut self) -> f64 {
        self.clock.tick(Instant::now());
        self.clock.now()
    }

    fn new_pane_id(&mut self) -> PaneId {
        self.next_id += 1;
        PaneId(self.next_id)
    }

    fn new_item_id(&mut self) -> ItemId {
        self.next_id += 1;
        ItemId(self.next_id)
    }

    fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.iter().find(|p| p.id == id)
    }

    fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }

    fn live_pane(&self, id: PaneId) -> bool {
        self.pane(id).is_some_and(|p| !p.closing)
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(PaneGroupEvent::ActiveItemChanged);
        cx.notify();
    }

    fn focus_active(&self, window: &mut Window, cx: &mut App) {
        if let Some(item) = self.active_item() {
            let handle = item.focus_handle(cx);
            handle.focus(window, cx);
            // Also defer focus so a newly mounted tab view receives keyboard focus right after layout.
            window.defer(cx, move |window, cx| {
                handle.focus(window, cx);
            });
        }
    }

    fn select_tab(&mut self, pane: PaneId, item: ItemId, window: &mut Window, cx: &mut Context<Self>) {
        let now = self.now();
        let animate = Theme::get(cx).animate();
        let was_active = pane == self.active;
        let Some(p) = self.pane_mut(pane) else { return };
        if p.closing {
            return;
        }
        let same = p.active == Some(item) && was_active;
        p.active = Some(item);
        self.set_active_pane(pane, now, animate);
        self.focus_active(window, cx);
        if !same {
            self.changed(cx);
        }
    }

    fn cycle_tab(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.active;
        let Some(p) = self.pane(pane) else { return };
        let live: Vec<ItemId> = p.tabs.iter().filter(|t| t.live()).map(|t| t.id).collect();
        if live.len() < 2 {
            return;
        }
        let at = p.active.and_then(|a| live.iter().position(|i| *i == a)).unwrap_or(0) as isize;
        let next = live[(at + by).rem_euclid(live.len() as isize) as usize];
        self.select_tab(pane, next, window, cx);
    }

    /// Switches the active pane; the rim glides from the old pane to the new one.
    fn set_active_pane(&mut self, pane: PaneId, now: f64, animate: bool) {
        if pane == self.active {
            return;
        }
        if self.zoomed.is_some_and(|z| z != pane) {
            self.unzoom(now, animate);
        }
        let bounds = self.geom.borrow().bounds;
        if let Some(b) = bounds
            && animate
            && self.rim_alpha.value(now) > 0.05
        {
            let layout = self.tree.layout(b, now, GAP);
            if let (Some(a), Some(n)) = (layout.visible(self.active), layout.visible(pane)) {
                let d = [a.x - n.x, a.y - n.y, a.w - n.w, a.h - n.h];
                for (m, d) in self.rim.iter_mut().zip(d) {
                    m.displace(d, now);
                }
            }
        } else {
            for m in self.rim.iter_mut() {
                m.set_target(0.0, now, false);
            }
        }
        self.active = pane;
    }

    fn unzoom(&mut self, now: f64, animate: bool) {
        self.zoomed = None;
        self.zoom.set_target(0.0, now, animate);
    }

    #[allow(clippy::too_many_arguments)]
    fn split_with(
        &mut self,
        pane: PaneId,
        dir: SplitDirection,
        tab: Tab,
        now: f64,
        animate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = if self.live_pane(pane) { pane } else { self.active };
        let new = self.new_pane_id();
        if !self.tree.split(pane, new, dir, now, animate) {
            return;
        }
        if self.zoomed.is_some() {
            self.unzoom(now, animate);
        }
        self.panes.push(Pane::new(new, tab));
        self.set_active_pane(new, now, animate);
        self.focus_active(window, cx);
        self.changed(cx);
        cx.emit(PaneGroupEvent::LayoutChanged);
    }

    /// Takes a pane out of the tree (it folds away when animated); the focus goes to the pane before it.
    fn remove_pane(&mut self, pane: PaneId, now: f64, animate: bool, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.tree.leaves();
        let Some(at) = before.iter().position(|p| *p == pane) else { return };
        if self.zoomed == Some(pane) || self.zoom_pane == Some(pane) {
            self.zoomed = None;
            self.zoom_pane = None;
            self.zoom.set_target(0.0, now, false);
        }
        if !self.tree.remove(pane, now, animate) {
            return;
        }
        if animate {
            if let Some(p) = self.pane_mut(pane) {
                p.closing = true;
            }
        } else {
            self.panes.retain(|p| p.id != pane);
        }
        let after = self.tree.leaves();
        if self.active == pane || !after.contains(&self.active) {
            let next = after[at.saturating_sub(1).min(after.len() - 1)];
            // the rim does not glide out of a closing pane: it fades over to the new one
            for m in self.rim.iter_mut() {
                m.set_target(0.0, now, false);
            }
            self.active = next;
            self.focus_active(window, cx);
        }
        self.changed(cx);
        cx.emit(PaneGroupEvent::LayoutChanged);
    }

    /// Takes a tab out of its pane for a move: the tab folds away there, and an emptied pane closes.
    fn take_tab(&mut self, pane: PaneId, item: ItemId, now: f64, animate: bool) -> Option<(Box<dyn PaneItem>, bool)> {
        let p = self.pane_mut(pane)?;
        let pos = p.pos(item)?;
        let boxed = p.tabs[pos].item.take()?;
        if p.active == Some(item) {
            p.active = p.successor(pos);
        }
        if animate {
            let tab = &mut p.tabs[pos];
            let g = tab.grow.value(now);
            tab.grow = Motion::at(springs::SNAPPY, g);
            tab.grow.set_target(0.0, now, true);
        } else {
            p.tabs.remove(pos);
        }
        let emptied = p.live_count() == 0;
        Some((boxed, emptied))
    }

    // ---- drag and drop ----

    fn drag_over_bar(&mut self, pane: PaneId, e: &DragMoveEvent<DraggedTab>, cx: &mut Context<Self>) {
        let d = e.drag(cx).clone();
        if d.group != cx.entity_id() {
            return;
        }
        let pos = e.event.position;
        let mine = |t: &Option<DropTarget>| matches!(t, Some(DropTarget { pane: p, kind: DropKind::Tabs(_) }) if *p == pane);
        if !e.bounds.contains(&pos) {
            if mine(&self.drop) {
                self.set_drop(None, None);
                cx.notify();
            }
            return;
        }
        let now = self.now();
        let Some(p) = self.pane_mut(pane) else { return };
        let x = f32::from(pos.x - e.bounds.origin.x) - BAR_PAD + p.scroll.value(now);
        // the live tabs' settled places
        let (mut xs, mut ws, mut ids) = (Vec::new(), Vec::new(), Vec::new());
        for (i, t) in p.tabs.iter().enumerate() {
            if t.live() {
                xs.push(p.xs.get(i).copied().unwrap_or(0.0));
                ws.push(p.ws.get(i).copied().unwrap_or(t.fit_w));
                ids.push(t.id);
            }
        }
        if d.pane == pane {
            let Some(from) = ids.iter().position(|i| *i == d.item) else { return };
            let to = insert_index(&xs, &ws, from, x);
            if to != from {
                reorder(p, d.item, to, now);
                cx.emit(PaneGroupEvent::LayoutChanged);
            }
            self.set_drop(Some(DropTarget { pane, kind: DropKind::Tabs(to) }), None);
        } else {
            let at = insert_index(&xs, &ws, usize::MAX, x);
            let caret_x = if at < xs.len() {
                xs[at] - TAB_GAP / 2.0
            } else {
                xs.last().zip(ws.last()).map(|(x, w)| x + w + TAB_GAP / 2.0).unwrap_or(0.0)
            };
            let scroll = p.scroll.value(now);
            let bx = f32::from(e.bounds.origin.x);
            let by = f32::from(e.bounds.origin.y);
            let caret = Rect::new(bx + BAR_PAD + caret_x - scroll - 1.0, by + TAB_TOP, 2.0, TAB_H);
            // the position among all tabs (closing ones too) to insert before
            let vec_at = if at < ids.len() { p.pos(ids[at]).unwrap_or(p.tabs.len()) } else { p.tabs.len() };
            self.set_drop(Some(DropTarget { pane, kind: DropKind::Tabs(vec_at) }), Some(caret));
        }
        cx.notify();
    }

    fn drag_over_content(&mut self, pane: PaneId, e: &DragMoveEvent<DraggedTab>, cx: &mut Context<Self>) {
        let d = e.drag(cx).clone();
        if d.group != cx.entity_id() {
            return;
        }
        let pos = e.event.position;
        let mine = |t: &Option<DropTarget>| matches!(t, Some(DropTarget { pane: p, kind: DropKind::Zone(_) }) if *p == pane);
        let rect = to_rect(e.bounds);
        let inside = e.bounds.contains(&pos);
        let z = zone(rect, f32::from(pos.x), f32::from(pos.y));
        let src_live = self.pane(d.pane).map(|p| p.live_count()).unwrap_or(0);
        let noop = d.pane == pane && (z == Zone::Center || src_live <= 1);
        if !inside || noop || !self.live_pane(pane) {
            if mine(&self.drop) {
                self.set_drop(None, None);
                cx.notify();
            }
            return;
        }
        let target = Some(DropTarget { pane, kind: DropKind::Zone(z) });
        if self.drop != target {
            self.set_drop(target, Some(zone_rect(rect, z)));
            cx.notify();
        }
    }

    /// Sets what a drop would do and where its highlight goes (`None`: no highlight).
    fn set_drop(&mut self, target: Option<DropTarget>, highlight: Option<Rect>) {
        let now = self.now();
        self.drop = target;
        match highlight {
            Some(r) => {
                let snap = self.overlay_alpha.value(now) < 0.05;
                for (m, v) in self.overlay.iter_mut().zip([r.x, r.y, r.w, r.h]) {
                    m.set_target(v, now, !snap);
                }
                self.overlay_alpha.set_target(1.0, now, true);
            }
            None => self.overlay_alpha.set_target(0.0, now, true),
        }
    }

    fn drop_tab(&mut self, d: &DraggedTab, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.drop.take();
        self.set_drop(None, None);
        self.dragging = None;
        cx.notify();
        if d.group != cx.entity_id() {
            return;
        }
        let Some(target) = target else { return };
        let now = self.now();
        let animate = Theme::get(cx).animate();
        match target.kind {
            DropKind::Tabs(_) if target.pane == d.pane => {}
            DropKind::Zone(Zone::Center) if target.pane == d.pane => {}
            DropKind::Tabs(at) => self.move_tab_into(d, target.pane, Some(at), now, animate, window, cx),
            DropKind::Zone(Zone::Center) => self.move_tab_into(d, target.pane, None, now, animate, window, cx),
            DropKind::Zone(Zone::Edge(dir)) => {
                if target.pane == d.pane && self.pane(d.pane).is_none_or(|p| p.live_count() <= 1) {
                    return;
                }
                let Some((item, emptied)) = self.take_tab(d.pane, d.item, now, animate) else { return };
                let tab = Tab::new(d.item, item, now, false, cx);
                self.split_with(target.pane, dir, tab, now, animate, window, cx);
                if emptied {
                    self.remove_pane(d.pane, now, animate, window, cx);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn move_tab_into(
        &mut self,
        d: &DraggedTab,
        to: PaneId,
        at: Option<usize>,
        now: f64,
        animate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.live_pane(to) {
            return;
        }
        let Some((item, emptied)) = self.take_tab(d.pane, d.item, now, animate) else { return };
        let id = d.item;
        let tab = Tab::new(id, item, now, animate, cx);
        let p = self.pane_mut(to).unwrap();
        let at = at.unwrap_or(p.tabs.len()).min(p.tabs.len());
        p.tabs.insert(at, tab);
        p.active = Some(id);
        self.set_active_pane(to, now, animate);
        if emptied {
            self.remove_pane(d.pane, now, animate, window, cx);
        }
        self.focus_active(window, cx);
        self.changed(cx);
        cx.emit(PaneGroupEvent::LayoutChanged);
    }

    // ---- dividers (called by the element) ----

    pub(crate) fn start_divider_drag(&mut self, drag: DividerDrag, cx: &mut Context<Self>) {
        self.divider_drag = Some(drag);
        cx.notify();
    }

    pub(crate) fn drag_divider(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(d) = self.divider_drag.clone() else { return };
        let now = self.now();
        let at = match d.axis {
            Axis::Horizontal => f32::from(pos.x),
            Axis::Vertical => f32::from(pos.y),
        };
        if self.tree.resize(&d.key, at, d.span, GAP, MIN_PANE, now) {
            cx.notify();
        }
    }

    pub(crate) fn end_divider_drag(&mut self, cx: &mut Context<Self>) {
        if self.divider_drag.take().is_some() {
            cx.emit(PaneGroupEvent::LayoutChanged);
            cx.notify();
        }
    }

    pub(crate) fn equalize_split(&mut self, path: &[usize], cx: &mut Context<Self>) {
        let now = self.now();
        self.tree.equalize_at(path, now, Theme::get(cx).animate());
        cx.emit(PaneGroupEvent::LayoutChanged);
        cx.notify();
    }

    pub(crate) fn hover_divider(&mut self, key: Option<DividerKey>, cx: &mut Context<Self>) {
        if self.hover_divider == key {
            return;
        }
        let now = self.now();
        let animate = Theme::get(cx).animate();
        if let Some(k) = &key {
            if self.glow_key.as_ref() != Some(k) {
                self.glow.set_target(0.0, now, false);
            }
            self.glow_key = Some(k.clone());
            self.glow.set_target(1.0, now, animate);
        } else {
            self.glow.set_target(0.0, now, animate);
        }
        self.hover_divider = key;
        cx.notify();
    }

    pub(crate) fn divider_drag(&self) -> Option<&DividerDrag> {
        self.divider_drag.as_ref()
    }

    pub(crate) fn hovered_divider(&self) -> Option<&DividerKey> {
        self.hover_divider.as_ref()
    }

    /// A press anywhere in a pane makes it the active one.
    pub(crate) fn pane_pressed(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_pane(pane, window, cx);
    }

    // ---- render ----

    /// Follows the keyboard focus: an item focused some other way (a click inside it) makes its pane active.
    fn sync_focus(&mut self, now: f64, animate: bool, window: &Window, cx: &mut Context<Self>) {
        let mut found = None;
        for p in self.panes.iter().filter(|p| !p.closing && p.id != self.active) {
            if let Some(item) = p.active_tab().and_then(|t| t.item.as_ref())
                && item.focus_handle(cx).contains_focused(window, cx)
            {
                found = Some(p.id);
                break;
            }
        }
        if let Some(id) = found {
            self.set_active_pane(id, now, animate);
            cx.emit(PaneGroupEvent::ActiveItemChanged);
        }
    }

    fn render_pane(&mut self, idx: usize, f: &Frame, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let id = self.panes[idx].id;
        let is_active = id == self.active;
        let show_bar = !(self.hide_single_tab_bar && self.panes[idx].live_count() <= 1);
        let bar = if show_bar { Some(self.render_tab_bar(idx, f, is_active, window, cx)) } else { None };
        let p = &self.panes[idx];
        let view = p.active_tab().and_then(|t| t.item.as_ref()).map(|i| i.view());
        let opacity = if self.zoom_pane.is_some_and(|z| z != id) { f.unzoomed_opacity } else { 1.0 };
        let content = div()
            .id(("pane-content", id.0))
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .when_some(view, |d, v| d.child(v.cached(StyleRefinement::default().size_full())))
            .on_drag_move::<DraggedTab>(cx.listener(move |this, e: &DragMoveEvent<DraggedTab>, _, cx| {
                this.drag_over_content(id, e, cx)
            }))
            .on_drop::<DraggedTab>(cx.listener(|this, d: &DraggedTab, window, cx| this.drop_tab(d, window, cx)));
        div()
            .size_full()
            .flex()
            .flex_col()
            .when(opacity < 1.0, |d| d.opacity(opacity))
            .children(bar)
            .child(content)
            .into_any_element()
    }

    fn any_spinner(&self) -> bool {
        self.panes.iter().flat_map(|p| p.tabs.iter()).any(|t| matches!(t.badge, Some(TabBadge::Working(None) | TabBadge::Sparkle(_))))
    }

    fn render_tab_bar(
        &mut self,
        idx: usize,
        f: &Frame,
        is_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let now = f.now;
        let p = f.palette;
        let id = self.panes[idx].id;

        // titles and natural widths
        for t in self.panes[idx].tabs.iter_mut() {
            if let Some(item) = &t.item {
                t.title = item.title(cx);
                t.icon = item.icon(cx);
                t.badge = item.badge(cx);
                t.color = item.color(cx);
            }
        }
        if self.panes[idx].tabs.iter().any(|t| t.badge.is_some_and(|b| b.animating())) {
            window.request_animation_frame();
        }
        if self.badge_tick.is_none() && self.any_spinner() {
            // about eight steps a second (Claude Code's star changes as often): a spinner needs no more, and every
            // frame would repaint the whole window
            self.badge_tick = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(std::time::Duration::from_millis(120)).await;
                    let go = this.update(cx, |this, cx| {
                        let spin = this.any_spinner();
                        if spin {
                            cx.notify();
                        } else {
                            this.badge_tick = None;
                        }
                        spin
                    });
                    if !matches!(go, Ok(true)) {
                        break;
                    }
                }
            }));
        }
        let natural: Vec<f32> = self.panes[idx]
            .tabs
            .iter()
            .map(|t| {
                let text = measure(&mut self.widths, &t.title, window, cx);
                // padding 10 + 4, icon 14, close 18, two gaps of 6, and a little air
                (text.ceil() + if t.icon.is_some() || t.badge.is_some() { 64.0 } else { 44.0 }).clamp(TAB_MIN, TAB_MAX)
            })
            .collect();

        let bar_w = {
            let g = self.geom.borrow();
            g.size_of(id).map(|r| r.w).or(g.bounds.map(|b| b.w)).unwrap_or(800.0)
        };
        let zoom_btn = f.multi || self.zoomed.is_some();
        let avail = bar_w - 2.0 * BAR_PAD - (2.0 * BTN + 6.0) - if zoom_btn { BTN + 6.0 } else { 0.0 };

        let pane = &mut self.panes[idx];
        // settled layout: live tabs fitted, closing ones 0 wide
        let live_w: Vec<f32> = pane.tabs.iter().zip(&natural).filter(|(t, _)| t.live()).map(|(_, w)| *w).collect();
        let mut fitted = fit(&live_w, avail.max(TAB_MIN), TAB_GAP).into_iter();
        let mut xs = Vec::with_capacity(pane.tabs.len());
        let mut ws = Vec::with_capacity(pane.tabs.len());
        let mut x = 0.0;
        for t in pane.tabs.iter_mut() {
            xs.push(x);
            if t.live() {
                let w = fitted.next().unwrap_or(TAB_MIN);
                t.fit_w = w;
                ws.push(w);
                x += w + TAB_GAP;
            } else {
                ws.push(0.0);
            }
        }
        let total = (x - TAB_GAP).max(0.0);

        // keep the active tab in view; the pill goes under it
        let active_pos = pane.active.and_then(|a| pane.pos(a));
        let mut scroll_to = 0.0;
        if total > avail {
            scroll_to = pane.scroll.target();
            if let Some(a) = active_pos {
                if xs[a] < scroll_to {
                    scroll_to = xs[a];
                } else if xs[a] + ws[a] > scroll_to + avail {
                    scroll_to = xs[a] + ws[a] - avail;
                }
            }
            scroll_to = scroll_to.clamp(0.0, total - avail);
        }
        pane.scroll.set_target(scroll_to, now, f.animate);
        if let Some(a) = active_pos {
            let animate = f.animate && pane.pill_set;
            pane.pill_x.set_target(xs[a], now, animate);
            pane.pill_w.set_target(ws[a], now, animate);
            pane.pill_set = true;
        }
        pane.xs = xs;
        pane.ws = ws;
        let scroll = pane.scroll.value(now);

        let mut bar = div()
            .id(("tab-bar", id.0))
            .relative()
            .flex_none()
            .h(px(BAR_H))
            .w_full()
            .overflow_hidden()
            .bg(f.bar_bg)
            .on_drag_move::<DraggedTab>(cx.listener(move |this, e: &DragMoveEvent<DraggedTab>, _, cx| {
                this.drag_over_bar(id, e, cx)
            }))
            .on_drop::<DraggedTab>(cx.listener(|this, d: &DraggedTab, window, cx| this.drop_tab(d, window, cx)));

        // where the tabs are drawn now: growing and folding widths, reorder slides
        let mut x = BAR_PAD - scroll;
        let mut placed = Vec::with_capacity(pane.tabs.len());
        for t in pane.tabs.iter() {
            let g = t.grow.value(now).max(0.0);
            let w = t.fit_w * g;
            placed.push((x + t.slide.value(now), w, g.min(1.0)));
            x += w + TAB_GAP * g.min(1.0);
        }
        let tabs_end = x;

        // empty part: a double-click asks for a new tab
        bar = bar.child(
            div()
                .id(("tab-fill", id.0))
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(tabs_end.max(0.0)))
                .right_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                        if e.click_count == 2 {
                            this.request_new_tab(id, window, cx);
                        }
                    }),
                ),
        );

        // the pill
        if active_pos.is_some() {
            let px_ = BAR_PAD - scroll + pane.pill_x.value(now);
            let pw = pane.pill_w.value(now).max(0.0);
            let fill = if is_active { p.tab_active } else { Hsla { a: p.tab_active.a * 0.6, ..p.tab_active } };
            bar = bar.child(
                div()
                    .absolute()
                    .top(px(TAB_TOP))
                    .left(px(px_))
                    .w(px(pw))
                    .h(px(TAB_H))
                    .rounded(px(7.))
                    .bg(fill)
                    .border_1()
                    .border_color(Hsla { a: p.border.a * if is_active { 1.0 } else { 0.5 }, ..p.border })
                    .when(is_active, |d| d.shadow_sm())
                    .child(
                        div()
                            .absolute()
                            .bottom(px(-1.))
                            .left(px((pw - 16.0).max(0.0) / 2.0))
                            .w(px(16.))
                            .h(px(2.))
                            .rounded(px(1.))
                            .bg(Hsla { a: f.accent_alpha * if is_active { 1.0 } else { 0.35 }, ..p.accent }),
                    ),
            );
        }

        let dragging = self.dragging;
        let group = cx.entity_id();
        let weak = cx.entity().downgrade();
        let pane = &self.panes[idx];
        for (t, (tx, tw, op)) in pane.tabs.iter().zip(placed) {
            if tw < 0.5 {
                continue;
            }
            let selected = pane.active == Some(t.id);
            let fg = if selected { p.text } else { p.text_secondary };
            let icon_color = if selected && is_active { p.accent } else { p.text_secondary };
            let ghost = !t.live() || dragging == Some(t.id);
            let item = t.id;
            let mut tab = div()
                .id(("tab", t.id.0))
                .group("inal-tab")
                .absolute()
                .top(px(TAB_TOP))
                .left(px(tx))
                .w(px(tw))
                .h(px(TAB_H))
                .flex()
                .items_center()
                .gap(px(6.))
                .pl(px(10.))
                .pr(px(4.))
                .rounded(px(7.))
                .overflow_hidden()
                .text_size(px(LABEL))
                .text_color(fg)
                .opacity(if dragging == Some(t.id) { 0.35 } else { op })
                .when_some(t.color, |d, c| {
                    let bg = Hsla { a: if selected { 0.24 } else { 0.14 }, ..c };
                    let hover_bg = Hsla { a: 0.24, ..c };
                    d.bg(bg)
                        .when(selected, |d| d.border_1().border_color(Hsla { a: 0.65, ..c }))
                        .when(!selected && !ghost, |d| d.hover(move |s| s.bg(hover_bg)))
                })
                .when(t.color.is_none() && !selected && !ghost, |d| d.hover(move |s| s.bg(p.hover)))
                .when_some(t.badge, |d, b| d.child(b.element(p.accent, p.danger, DONE_GREEN, p.text_secondary)))
                .when(t.badge.is_none(), |d| {
                    d.when_some(t.icon.clone(), |d, path| {
                        d.child(svg().path(path).size(px(14.)).flex_none().text_color(icon_color))
                    })
                })
                .child(div().flex_1().min_w_0().truncate().child(t.title.clone()));
            if t.live() {
                tab = tab
                    .child(
                        div()
                            .id(("tab-close", t.id.0))
                            .flex_none()
                            .size(px(18.))
                            .rounded(px(5.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(if selected { 0.7 } else { 0.0 })
                            .group_hover("inal-tab", |s| s.opacity(1.0))
                            .hover(move |s| s.bg(p.hover))
                            .child(icon(IconName::X, px(12.), p.text_secondary))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| this.close_item(id, item, false, window, cx)),
                            )
                            .tooltip(|window, cx| inal_ui::widgets::tooltip(t!("Close tab").into(), None, window, cx)),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                            this.select_tab(id, item, window, cx);
                            if e.click_count == 2 {
                                cx.emit(PaneGroupEvent::TabRenameRequested { pane: id, item });
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, window, cx| this.close_item(id, item, false, window, cx)),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |_, e: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            cx.emit(PaneGroupEvent::TabContextMenu { pane: id, item, position: e.position });
                        }),
                    );
                let dragged = DraggedTab {
                    group,
                    pane: id,
                    item,
                    title: t.title.clone(),
                    icon: t.icon.clone(),
                    width: t.fit_w,
                };
                let weak = weak.clone();
                tab = tab.on_drag(dragged, move |d, _offset, _window, cx| {
                    let item = d.item;
                    weak.update(cx, |this, cx| {
                        this.dragging = Some(item);
                        cx.notify();
                    })
                    .ok();
                    let d = d.clone();
                    cx.new(|_| TabPreview { title: d.title, icon: d.icon, width: d.width })
                });
            }
            bar = bar.child(tab);
        }

        // "+" and its menu arrow, right after the tabs
        let plus_x = (tabs_end + 2.0).min(bar_w - BAR_PAD - 2.0 * BTN - if zoom_btn { BTN + 6.0 } else { 0.0 });
        let w1 = weak.clone();
        let w2 = weak.clone();
        bar = bar.child(
            div()
                .absolute()
                .top(px((BAR_H - BTN) / 2.0))
                .left(px(plus_x.max(BAR_PAD)))
                .flex()
                .items_center()
                .child({
                    let new_tab_key = match inal_ui::Settings::get(cx).keybindings.get("new_tab") {
                        Some(k) if k.trim().is_empty() => None,
                        Some(k) => Some(k.trim().to_string()),
                        None => Some("ctrl-shift-t".to_string()),
                    };
                    icon_button(("tab-new", id.0), IconName::Plus)
                        .size(px(BTN))
                        .tooltip(t!("New tab"))
                        .maybe_keys(new_tab_key)
                        .on_click(move |_, window, cx| {
                            w1.update(cx, |this, cx| this.request_new_tab(id, window, cx)).ok();
                        })
                })
                .child(
                    icon_button(("tab-menu", id.0), IconName::ChevronDown)
                        .size(px(BTN - 6.0))
                        .tooltip(t!("New tab options"))
                        .on_click(move |e, window, cx| {
                            let position = e.position();
                            w2.update(cx, |this, cx| {
                                this.activate_pane(id, window, cx);
                                cx.emit(PaneGroupEvent::NewTabMenu { pane: id, position });
                            })
                            .ok();
                        }),
                ),
        );

        if zoom_btn {
            let zoomed = self.zoomed == Some(id);
            let w3 = weak.clone();
            bar = bar.child(
                div().absolute().top(px((BAR_H - BTN) / 2.0)).right(px(BAR_PAD)).child(
                    icon_button(("tab-zoom", id.0), if zoomed { IconName::Minimize2 } else { IconName::Maximize2 })
                        .size(px(BTN))
                        .active(zoomed)
                        .tooltip(if zoomed { t!("Restore pane") } else { t!("Maximize pane") })
                        .on_click(move |_, window, cx| {
                            w3.update(cx, |this, cx| {
                                this.activate_pane(id, window, cx);
                                this.toggle_zoom(cx);
                            })
                            .ok();
                        }),
                ),
            );
        }
        bar.into_any_element()
    }

    fn request_new_tab(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_pane(pane, window, cx);
        cx.emit(PaneGroupEvent::NewTabRequested { pane });
    }
}

/// Per-render values shared by the panes.
struct Frame {
    now: f64,
    animate: bool,
    multi: bool,
    palette: Palette,
    bar_bg: Hsla,
    unzoomed_opacity: f32,
    accent_alpha: f32,
}

impl Render for PaneGroup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = self.now();
        let theme = Theme::get(cx);
        let animate = theme.animate();
        let palette = *theme.palette();
        let bar_bg = theme.terminal_background();
        let chrome = Chrome {
            bg: theme.terminal_background(),
            divider: palette.divider,
            accent: palette.accent,
            dim: if palette.dark { hsla(0., 0., 0., 0.20) } else { hsla(0., 0., 1., 0.32) },
        };

        // closed panes and tabs that finished folding
        let gone = self.tree.cleanup(now);
        if !gone.is_empty() {
            self.panes.retain(|p| !gone.contains(&p.id));
        }
        for p in self.panes.iter_mut() {
            p.tabs.retain(|t| t.live() || t.grow.running(now));
        }
        if !cx.has_active_drag() {
            self.dragging = None;
            if self.drop.is_some() {
                self.drop = None;
                self.overlay_alpha.set_target(0.0, now, animate);
            }
        }
        self.sync_focus(now, animate, window, cx);

        let live = self.tree.leaves();
        let multi = live.len() > 1;
        if !self.live_pane(self.active)
            && let Some(first) = live.first()
        {
            self.active = *first;
        }

        // zoom
        if self.zoomed.is_none() && !self.zoom.running(now) {
            self.zoom_pane = None;
        }
        let z = self.zoom.value(now).clamp(0.0, 1.2);

        // rim and dimming
        let show_rim = multi && self.zoomed.is_none();
        self.rim_alpha.set_target(if show_rim { 1.0 } else { 0.0 }, now, animate);
        let active = self.active;
        for p in self.panes.iter_mut() {
            let dim = multi && !p.closing && p.id != active && self.zoomed.is_none();
            p.dim.set_target(if dim { 1.0 } else { 0.0 }, now, animate);
        }

        let frame = Frame {
            now,
            animate,
            multi,
            palette,
            bar_bg,
            unzoomed_opacity: (1.0 - z).clamp(0.0, 1.0),
            accent_alpha: if multi { 0.9 } else { 0.0 },
        };

        // panes, the zoomed one last so it draws on top
        let mut order = self.tree.all_leaves();
        if let Some(zp) = self.zoom_pane
            && let Some(i) = order.iter().position(|p| *p == zp)
        {
            let zp = order.remove(i);
            order.push(zp);
        }
        let mut children = Vec::with_capacity(order.len());
        for pid in order {
            let Some(idx) = self.panes.iter().position(|p| p.id == pid) else { continue };
            if self.zoom_pane.is_some_and(|zp| zp != pid) && frame.unzoomed_opacity <= 0.001 {
                continue;
            }
            let element = self.render_pane(idx, &frame, window, cx);
            let dim = self.panes[idx].dim.value(now).clamp(0.0, 1.0);
            children.push(PaneChild { id: pid, element, dim });
        }

        let rim_alpha = self.rim_alpha.value(now).clamp(0.0, 1.0);
        let rim = (rim_alpha > 0.001).then(|| (self.active, self.rim.map(|m| m.value(now)), rim_alpha));
        let overlay_alpha = self.overlay_alpha.value(now).clamp(0.0, 1.0);
        let overlay = (overlay_alpha > 0.001).then(|| {
            let [x, y, w, h] = self.overlay.map(|m| m.value(now));
            (Rect::new(x, y, w, h), overlay_alpha)
        });
        let glow_v = self.glow.value(now).clamp(0.0, 1.0);
        let glow = self.glow_key.clone().filter(|_| glow_v > 0.001).map(|k| (k, glow_v));

        let animating = self.tree.animating(now)
            || self.zoom.running(now)
            || self.rim.iter().any(|m| m.running(now))
            || self.rim_alpha.running(now)
            || self.overlay.iter().any(|m| m.running(now))
            || self.overlay_alpha.running(now)
            || self.glow.running(now)
            || self.panes.iter().any(|p| p.animating(now));
        if animating {
            window.request_animation_frame();
        }

        PaneLayoutElement {
            view: cx.entity(),
            tree: self.tree.clone(),
            now,
            gap: GAP,
            children,
            zoom: self.zoom_pane.map(|p| (p, z.clamp(0.0, 1.0), self.zoomed.is_some())),
            rim,
            overlay,
            glow,
            chrome,
            geom: self.geom.clone(),
        }
    }
}

/// A title's width in the tab font (cached; the cache empties when the theme changes).
fn measure(cache: &mut HashMap<SharedString, f32>, text: &SharedString, window: &mut Window, cx: &App) -> f32 {
    if let Some(w) = cache.get(text) {
        return *w;
    }
    let run = TextRun {
        len: text.len(),
        font: font(Theme::get(cx).fonts.ui_family.clone()),
        color: black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let w = f32::from(window.text_system().shape_line(text.clone(), px(LABEL), &[run], None).width);
    if cache.len() > 512 {
        cache.clear();
    }
    cache.insert(text.clone(), w);
    w
}

/// Folds tab `pos` away (the item goes now) and picks the next active tab.
fn fold_tab(p: &mut Pane, pos: usize, now: f64, animate: bool) {
    let id = p.tabs[pos].id;
    if p.active == Some(id) {
        p.active = p.successor(pos);
    }
    if animate {
        let t = &mut p.tabs[pos];
        t.item = None;
        let g = t.grow.value(now);
        t.grow = Motion::at(springs::SNAPPY, g);
        t.grow.set_target(0.0, now, true);
    } else {
        p.tabs.remove(pos);
    }
}

/// Moves tab `id` to live index `to`; the tabs that move slide from where they were.
fn reorder(p: &mut Pane, id: ItemId, to: usize, now: f64) {
    let before: Vec<(ItemId, f32)> = settled_xs(p);
    let Some(from) = p.pos(id) else { return };
    let tab = p.tabs.remove(from);
    let live_pos: Vec<usize> = p.tabs.iter().enumerate().filter(|(_, t)| t.live()).map(|(i, _)| i).collect();
    let at = live_pos.get(to).copied().unwrap_or(p.tabs.len());
    p.tabs.insert(at, tab);
    let after = settled_xs(p);
    // the settled places follow at once, so the next pointer move sees the new order
    p.xs.clear();
    p.ws.clear();
    let mut x = 0.0;
    for t in p.tabs.iter() {
        p.xs.push(x);
        let w = if t.live() { t.fit_w } else { 0.0 };
        p.ws.push(w);
        if t.live() {
            x += w + TAB_GAP;
        }
    }
    for (tid, x1) in after {
        if let Some((_, x0)) = before.iter().find(|(b, _)| *b == tid)
            && let Some(t) = p.tabs.iter_mut().find(|t| t.id == tid)
        {
            t.slide.displace(x0 - x1, now);
        }
    }
}

/// Each live tab's settled x from its fitted width.
fn settled_xs(p: &Pane) -> Vec<(ItemId, f32)> {
    let mut x = 0.0;
    let mut out = Vec::with_capacity(p.tabs.len());
    for t in p.tabs.iter().filter(|t| t.live()) {
        out.push((t.id, x));
        x += t.fit_w + TAB_GAP;
    }
    out
}

fn to_rect(b: Bounds<Pixels>) -> Rect {
    Rect::new(f32::from(b.origin.x), f32::from(b.origin.y), f32::from(b.size.width), f32::from(b.size.height))
}

/// The floating tab under the pointer while a tab is dragged.
struct TabPreview {
    title: SharedString,
    icon: Option<SharedString>,
    width: f32,
}

impl Render for TabPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Theme::get(cx).palette();
        div()
            .w(px(self.width.max(TAB_MIN)))
            .h(px(TAB_H))
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(10.))
            .rounded(px(7.))
            .bg(Hsla { a: 1.0, ..p.card_bg })
            .border_1()
            .border_color(Hsla { a: 0.55, ..p.accent })
            .shadow_lg()
            .text_size(px(LABEL))
            .text_color(p.text)
            .when_some(self.icon.clone(), |d, path| d.child(svg().path(path).size(px(14.)).flex_none().text_color(p.accent)))
            .child(div().flex_1().min_w_0().truncate().child(self.title.clone()))
    }
}

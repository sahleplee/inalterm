//! The command palette (Ctrl+Shift+P): every action of the app and the terminal, found by a few letters. "Select
//! theme" turns it into a theme picker that shows each theme on the whole window while the selection rests on it.
//!
//! It runs nothing itself: a chosen row goes back to the window as a `Cmd`. Search is `fuzzy` (plain, tested). Adapted
//! from HyperTask's palette (same author, MIT).

// highlight runs are lists of ranges, often a list of one
#![allow(clippy::single_range_in_vec_init)]

use std::ops::Range;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use inal_ui::icons::{IconName, icon};
use inal_ui::motion::{Clock, Motion, Spring, springs};
use inal_ui::widgets::kbd_hint;
use inal_ui::{Theme, t};

actions!(inalterm_palette, [PaletteUp, PaletteDown, PalettePageUp, PalettePageDown, PaletteRun, PaletteClose]);

pub const CONTEXT: &str = "Palette";
/// The palette's keys work inside its search field: "Palette > Input" is as deep as the field's own bindings and is
/// added after them, so it wins.
const FIELD: &str = "Palette > Input";
const ROW_H: f32 = 36.;
const SHOWN: usize = 10;
/// How far the panel rises as it opens.
const RISE: f32 = 14.;
const OPEN: Spring = Spring::new(26.0, 0.82);

pub fn bind_keys(cx: &mut App) {
    let f = Some(FIELD);
    cx.bind_keys([
        KeyBinding::new("up", PaletteUp, f),
        KeyBinding::new("down", PaletteDown, f),
        KeyBinding::new("ctrl-p", PaletteUp, f),
        KeyBinding::new("ctrl-n", PaletteDown, f),
        KeyBinding::new("pageup", PalettePageUp, f),
        KeyBinding::new("pagedown", PalettePageDown, f),
        KeyBinding::new("enter", PaletteRun, f),
        KeyBinding::new("escape", PaletteClose, f),
        KeyBinding::new("escape", PaletteClose, Some(CONTEXT)),
    ]);
}

/// What a row does.
pub enum Cmd {
    /// An action, dispatched to whatever had the keyboard before the palette opened.
    Action(Box<dyn Action>),
    /// A new tab with this shell.
    Shell(String),
    /// Apply a theme ("" is rustyfiles' look).
    Theme(String),
    /// Apply an icon theme ("" is the built-in icons).
    IconTheme(String),
    /// Show another list in the palette.
    Open(Mode),
}

impl Clone for Cmd {
    fn clone(&self) -> Self {
        match self {
            Cmd::Action(a) => Cmd::Action(a.boxed_clone()),
            Cmd::Shell(s) => Cmd::Shell(s.clone()),
            Cmd::Theme(s) => Cmd::Theme(s.clone()),
            Cmd::IconTheme(s) => Cmd::IconTheme(s.clone()),
            Cmd::Open(m) => Cmd::Open(*m),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Commands,
    Themes,
    IconThemes,
    Shells,
}

/// One line of a list.
#[derive(Clone)]
pub struct Row {
    pub title: SharedString,
    /// Words that find it too (English names while the UI is Turkish, synonyms).
    pub keywords: String,
    pub icon: IconName,
    pub keys: Option<SharedString>,
    /// Two colours (background, accent) drawn as a swatch: themes.
    pub swatch: Option<(Hsla, Hsla)>,
    /// A small note on the right ("current").
    pub note: Option<SharedString>,
    /// A theme shown while the selection rests here.
    pub preview: Option<String>,
    pub cmd: Cmd,
}

impl Row {
    pub fn new(title: impl Into<SharedString>, icon: IconName, cmd: Cmd) -> Self {
        Row { title: title.into(), keywords: String::new(), icon, keys: None, swatch: None, note: None, preview: None, cmd }
    }

    pub fn maybe_keys(mut self, keys: Option<String>) -> Self {
        self.keys = keys.map(SharedString::from);
        self
    }

    pub fn keywords(mut self, words: &str) -> Self {
        self.keywords = words.to_lowercase();
        self
    }
}

pub enum PaletteEvent {
    Run(Cmd),
    /// It started to fade out: the window gives the keyboard back.
    Closing,
    /// The palette has faded out: the window lets go of it.
    Gone,
}

impl EventEmitter<PaletteEvent> for Palette {}

/// Builds the rows of a list (the window knows the app's state: shells, themes).
pub type Source = Box<dyn Fn(Mode, &App) -> Vec<Row>>;

pub struct Palette {
    input: Entity<InputState>,
    source: Source,
    mode: Mode,
    /// The mode the palette was opened in (Esc in a sub-list goes back to it).
    first_mode: Mode,
    rows: Vec<Row>,
    /// (row index, highlighted title ranges) for the current query, best first.
    hits: Vec<(usize, Vec<Range<usize>>)>,
    selected: usize,
    scroll: usize,
    clock: Clock,
    appear: Motion,
    pill: Motion,
    closing: bool,
    /// A theme is being previewed (put back on close unless one was chosen).
    previewing: bool,
    _subs: Vec<Subscription>,
}

impl Palette {
    pub fn new(mode: Mode, source: Source, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder(mode)));
        let subs = vec![
            cx.subscribe(&input, |this, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.search(cx);
                }
            }),
            // opened before the shells were found: their rows come in when they are
            cx.observe_global::<crate::shells::Shells>(|this, cx| {
                if !matches!(this.mode, Mode::Commands | Mode::Shells) {
                    return;
                }
                this.rows = (this.source)(this.mode, cx);
                this.search(cx);
                cx.notify();
            }),
        ];
        input.update(cx, |i, cx| i.focus(window, cx));
        let animate = Theme::get(cx).animate();
        let mut clock = Clock::new();
        clock.tick(std::time::Instant::now());
        let mut appear = Motion::at(OPEN, 0.);
        appear.set_target(1., clock.now(), animate);
        let mut this = Self {
            input,
            source,
            mode,
            first_mode: mode,
            rows: Vec::new(),
            hits: Vec::new(),
            selected: 0,
            scroll: 0,
            clock,
            appear,
            pill: Motion::at(springs::SNAPPY, 0.),
            closing: false,
            previewing: false,
            _subs: subs,
        };
        this.load(mode, cx);
        this
    }

    fn load(&mut self, mode: Mode, cx: &mut Context<Self>) {
        self.mode = mode;
        self.rows = (self.source)(mode, cx);
        self.search(cx);
        // a picker starts on the current choice
        if let Some(at) = self.hits.iter().position(|(i, _)| self.rows[*i].note.is_some()) {
            self.select(at, false, cx);
        }
    }

    fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Whether `f` is the palette's search field.
    pub fn owns(&self, f: &FocusHandle, cx: &App) -> bool {
        &self.input.read(cx).focus_handle(cx) == f
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        let q: Vec<char> = self.query(cx).trim().to_lowercase().chars().collect();
        let mut hits: Vec<(i32, usize, Vec<Range<usize>>)> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                let title = r.title.to_lowercase();
                let by_title = fuzzy(&q, &title);
                let by_words = fuzzy(&q, &r.keywords).map(|(s, _)| (s - 50, Vec::new()));
                let (score, ranges) = match (by_title, by_words) {
                    (Some(a), Some(b)) => if a.0 >= b.0 { a } else { b },
                    (a, b) => a.or(b)?,
                };
                Some((score, i, char_ranges_to_bytes(&r.title, &ranges)))
            })
            .collect();
        if !q.is_empty() {
            // stable: equal scores keep the list's own order
            hits.sort_by_key(|h| std::cmp::Reverse(h.0));
        }
        self.hits = hits.into_iter().map(|(_, i, r)| (i, r)).collect();
        self.selected = 0;
        self.scroll = 0;
        self.pill.set_target(0., self.clock.now(), false);
        self.on_selection(cx);
        cx.notify();
    }

    fn select(&mut self, at: usize, glide: bool, cx: &mut Context<Self>) {
        let n = self.hits.len();
        if n == 0 {
            return;
        }
        let at = at.min(n - 1);
        if at == self.selected && glide {
            return;
        }
        self.selected = at;
        // keep the selection in the window of rows shown; the pill moves with the rows when they scroll
        let old_scroll = self.scroll;
        if at < self.scroll {
            self.scroll = at;
        } else if at >= self.scroll + SHOWN {
            self.scroll = at + 1 - SHOWN;
        }
        let now = self.clock.now();
        if self.scroll != old_scroll {
            self.pill.displace((old_scroll as f32 - self.scroll as f32) * ROW_H, now);
        }
        let animate = glide && Theme::get(cx).animate();
        self.pill.set_target((at - self.scroll) as f32 * ROW_H, now, animate);
        self.on_selection(cx);
        cx.notify();
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let n = self.hits.len() as isize;
        if n == 0 {
            return;
        }
        let at = if by.abs() == 1 { (self.selected as isize + by).rem_euclid(n) } else { (self.selected as isize + by).clamp(0, n - 1) };
        self.select(at as usize, true, cx);
    }

    /// Shows the selected theme on the window while picking.
    fn on_selection(&mut self, cx: &mut Context<Self>) {
        if self.mode != Mode::Themes {
            return;
        }
        let name = self.hits.get(self.selected).and_then(|(i, _)| self.rows[*i].preview.clone());
        if let Some(name) = name {
            inal_zed::preview_theme(Some(&name), cx);
            self.previewing = true;
        }
    }

    fn choose(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        let Some(cmd) = self.hits.get(at).map(|(i, _)| self.rows[*i].cmd.clone()) else { return };
        if let Cmd::Open(mode) = cmd {
            self.switch(mode, window, cx);
            return;
        }
        if matches!(cmd, Cmd::Theme(_)) {
            // the window applies the chosen theme: nothing to put back
            self.previewing = false;
        }
        cx.emit(PaletteEvent::Run(cmd));
        self.close(cx);
    }

    /// Shows another list, with an empty search field.
    fn switch(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |i, cx| {
            i.set_value("", window, cx);
            i.set_placeholder(placeholder(mode), window, cx);
        });
        self.load(mode, cx);
    }

    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != self.first_mode {
            self.put_back_preview(cx);
            self.switch(self.first_mode, window, cx);
        } else {
            self.close(cx);
        }
    }

    fn put_back_preview(&mut self, cx: &mut Context<Self>) {
        if self.previewing {
            self.previewing = false;
            inal_zed::preview_theme(None, cx);
        }
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.put_back_preview(cx);
        cx.emit(PaletteEvent::Closing);
        let now = self.clock.now();
        self.appear = Motion::at(springs::SNAPPY, self.appear.value(now).clamp(0., 1.));
        self.appear.set_target(0., now, Theme::get(cx).animate());
        cx.notify();
    }
}

fn placeholder(mode: Mode) -> &'static str {
    match mode {
        Mode::Commands => t!("Type a command"),
        Mode::Themes => t!("Select a theme (arrows preview it)"),
        Mode::IconThemes => t!("Select an icon theme"),
        Mode::Shells => t!("Open a new tab with"),
    }
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.clock.tick(std::time::Instant::now());
        let now = self.clock.now();
        let v = self.appear.value(now);
        let moving = self.appear.running(now) || self.pill.running(now);
        if self.closing && (!self.appear.running(now) || v <= 0.02) {
            // faded out: the window drops the palette
            cx.defer_in(window, |_, _, cx| cx.emit(PaletteEvent::Gone));
        } else if moving {
            window.request_animation_frame();
        }
        let fade = v.clamp(0., 1.);
        let theme = Theme::get(cx);
        let p = *theme.palette();
        let viewport = window.viewport_size();
        let full_w = (f32::from(viewport.width) - 32.).clamp(300., 640.);
        // grows from 94% as it opens: reads as a scale without scaling the text
        let width = full_w * (0.94 + 0.06 * v.min(1.05));
        let top = (f32::from(viewport.height) * 0.11).max(10.) - (1. - v) * RISE;
        let pill_y = self.pill.value(now);

        let query = self.query(cx);
        let end = (self.scroll + SHOWN).min(self.hits.len());
        let mut list = div().relative().h(px(ROW_H * (end - self.scroll) as f32));
        if !self.hits.is_empty() {
            // the selection pill glides under the rows
            list = list.child(
                div()
                    .absolute()
                    .left(px(6.))
                    .right(px(6.))
                    .top(px(pill_y))
                    .h(px(ROW_H))
                    .rounded(px(8.))
                    .bg(p.selection)
                    .child(div().absolute().left(px(0.)).top(px(10.)).bottom(px(10.)).w(px(3.)).rounded(px(1.5)).bg(p.accent)),
            );
        }
        for (slot, at) in (self.scroll..end).enumerate() {
            let (ri, ranges) = &self.hits[at];
            let row = &self.rows[*ri];
            let selected = at == self.selected;
            let title = StyledText::new(row.title.clone()).with_highlights(
                ranges.iter().map(|r| (r.clone(), HighlightStyle { color: Some(p.accent), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() })),
            );
            let lead: AnyElement = match row.swatch {
                Some((bg, accent)) => div()
                    .size(px(16.))
                    .flex_none()
                    .rounded(px(5.))
                    .bg(bg)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().size(px(6.)).rounded_full().bg(accent))
                    .into_any_element(),
                None => icon(row.icon, px(15.), if selected { p.accent } else { p.text_tertiary }).flex_none().into_any_element(),
            };
            list = list.child(
                div()
                    .id(("palette-row", at))
                    .absolute()
                    .left(px(6.))
                    .right(px(6.))
                    .top(px(slot as f32 * ROW_H))
                    .h(px(ROW_H))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .cursor_pointer()
                    .child(lead)
                    .child(div().flex_1().min_w_0().truncate().text_color(if selected { p.text } else { p.text_secondary }).child(title))
                    .when_some(row.note.clone(), |d, note| {
                        d.child(div().flex_none().px(px(6.)).py(px(1.)).rounded(px(4.)).text_xs().bg(p.tile_bg).text_color(p.text_secondary).child(note))
                    })
                    .when_some(row.keys.clone(), |d, keys| d.child(div().flex_none().text_color(p.text_tertiary).child(kbd_hint(&keys))))
                    .on_mouse_move(cx.listener(move |this, _: &MouseMoveEvent, _, cx| {
                        if this.selected != at {
                            this.select(at, true, cx);
                        }
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| this.choose(at, window, cx))),
            );
        }

        let empty = self.hits.is_empty();
        let heading: Option<&'static str> = match self.mode {
            Mode::Commands => None,
            Mode::Themes => Some(t!("Theme")),
            Mode::IconThemes => Some(t!("Icon theme")),
            Mode::Shells => Some(t!("New tab")),
        };
        let count = self.hits.len();
        let shadow = BoxShadow {
            color: Hsla { a: 0.28 * fade, ..gpui_kit::black() },
            offset: point(px(0.), px(18.)),
            blur_radius: px(48.),
            spread_radius: px(-8.),
            inset: false,
        };
        div()
            .id("palette")
            .key_context(CONTEXT)
            .absolute()
            .inset_0()
            .occlude()
            .on_action(cx.listener(|this, _: &PaletteUp, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &PaletteDown, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &PalettePageUp, _, cx| this.step(-(SHOWN as isize), cx)))
            .on_action(cx.listener(|this, _: &PalettePageDown, _, cx| this.step(SHOWN as isize, cx)))
            .on_action(cx.listener(|this, _: &PaletteRun, window, cx| {
                let at = this.selected;
                this.choose(at, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PaletteClose, window, cx| this.escape(window, cx)))
            .bg(Hsla { a: 0.22 * fade, ..gpui_kit::black() })
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.close(cx)))
            .flex()
            .justify_center()
            .items_start()
            .child(
                div()
                    .mt(px(top))
                    .w(px(width))
                    .opacity(fade)
                    .flex()
                    .flex_col()
                    .rounded(px(14.))
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow(vec![shadow])
                    .overflow_hidden()
                    .text_sm()
                    .text_color(p.text)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .h(px(50.))
                            .px(px(14.))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(icon(IconName::Search, px(16.), p.text_tertiary))
                            .when_some(heading, |d, h| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .px(px(8.))
                                        .py(px(2.))
                                        .rounded(px(6.))
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .bg(Hsla { a: 0.16, ..p.accent })
                                        .text_color(p.accent)
                                        .child(h),
                                )
                            })
                            .child(div().flex_1().child(Input::new(&self.input).appearance(false).bordered(false).focus_bordered(false))),
                    )
                    .child(div().h(px(1.)).bg(p.divider))
                    .child(div().py(px(6.)).child(list))
                    .when(empty, |d| {
                        let q = query.trim().to_string();
                        d.child(
                            div()
                                .px(px(18.))
                                .py(px(14.))
                                .text_color(p.text_tertiary)
                                .child(inal_ui::i18n::fill(t!("Nothing matches \"{q}\""), &[("q", &q)])),
                        )
                    })
                    .child(
                        div()
                            .px(px(14.))
                            .py(px(7.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .border_t_1()
                            .border_color(p.divider)
                            .text_xs()
                            .text_color(p.text_tertiary)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(12.))
                                    .child(div().flex().items_center().gap(px(4.)).child(kbd_hint("up")).child(kbd_hint("down")).child(t!("move")))
                                    .child(div().flex().items_center().gap(px(4.)).child(kbd_hint("enter")).child(t!("run")))
                                    .child(div().flex().items_center().gap(px(4.)).child(kbd_hint("escape")).child(if self.mode == self.first_mode { t!("close") } else { t!("back") })),
                            )
                            .child(format!("{count}")),
                    ),
            )
    }
}

/// How well `q` matches `text` (both lower case), and the matched characters as runs of char indices; `None` when it
/// does not. An exact match beats a prefix, which beats a word start, which beats a run inside a word, which beats
/// letters in order with gaps.
pub fn fuzzy(q: &[char], text: &str) -> Option<(i32, Vec<Range<usize>>)> {
    if q.is_empty() {
        return Some((0, Vec::new()));
    }
    let t: Vec<char> = text.chars().collect();
    if t.len() < q.len() {
        return None;
    }
    let slack = (t.len() - q.len()).min(100) as i32;
    if t == q {
        return Some((1000, vec![0..t.len()]));
    }
    if let Some(at) = t.windows(q.len()).position(|w| w == q) {
        let word_start = at == 0 || !t[at - 1].is_alphanumeric();
        let score = match (at, word_start) {
            (0, _) => 800 - slack,
            (_, true) => 600 - slack - (at.min(50) as i32),
            _ => 400 - slack - (at.min(50) as i32),
        };
        return Some((score, vec![at..at + q.len()]));
    }
    let mut score = 100;
    let mut from = 0;
    let mut last: Option<usize> = None;
    let mut runs: Vec<Range<usize>> = Vec::new();
    for &c in q {
        let at = from + t[from..].iter().position(|x| *x == c)?;
        if last.is_some_and(|l| at == l + 1) {
            score += 8;
            if let Some(r) = runs.last_mut() {
                r.end = at + 1;
            }
        } else {
            score -= (at - last.map_or(0, |l| l + 1)).min(20) as i32;
            runs.push(at..at + 1);
        }
        if at == 0 || !t[at - 1].is_alphanumeric() {
            score += 6;
        }
        last = Some(at);
        from = at + 1;
    }
    Some((score.clamp(1, 299), runs))
}

/// Char-index runs to byte ranges of `text` (lower-casing can change lengths: then no highlight).
fn char_ranges_to_bytes(text: &str, ranges: &[Range<usize>]) -> Vec<Range<usize>> {
    if ranges.is_empty() || text.to_lowercase().chars().count() != text.chars().count() {
        return Vec::new();
    }
    let offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).chain(std::iter::once(text.len())).collect();
    ranges.iter().filter(|r| r.end < offsets.len()).map(|r| offsets[r.start]..offsets[r.end]).collect()
}

#[cfg(test)]
mod tests {
    // not `super::*`: gpui's glob brings its own `test` macro
    use super::{char_ranges_to_bytes, fuzzy};

    fn q(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn ranking() {
        let exact = fuzzy(&q("split right"), "split right").unwrap().0;
        let prefix = fuzzy(&q("split"), "split right").unwrap().0;
        let word = fuzzy(&q("right"), "split right").unwrap().0;
        let scattered = fuzzy(&q("sr"), "split right").unwrap().0;
        assert!(exact > prefix && prefix > word && word > scattered);
        assert!(fuzzy(&q("xyz"), "split right").is_none());
    }

    #[test]
    fn highlight_runs() {
        assert_eq!(fuzzy(&q("spr"), "split right").unwrap().1, vec![0..2, 6..7]);
        assert_eq!(char_ranges_to_bytes("Şık tab", &[0..2]), vec![0..4]);
    }
}

//! The settings page, shown as a tab. Every control writes `inal_ui::Settings` at once (saved to
//! `%APPDATA%\inalterm\settings.toml` and applied live); nothing here keeps a copy of its own.
//!
//! The page opens on a specimen: a small terminal drawn with the chosen font, colours, cursor and opacity, over the
//! window's real backdrop, so every change shows where it matters. Themes are little terminals too; pointing at one
//! shows it on the whole window, a click keeps it. "New theme" opens an editor under the specimen: a dozen colours
//! and the 16 ANSI ones, saved as an ordinary Zed theme file in `%APPDATA%\inalterm\themes`.
//!
//! Motion answers what the user does: the nav marker and the scroll glide to a section, segmented pills and switch
//! knobs slide, all on springs (instant with animations off).

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use inal_ui::icons::{IconName, icon};
use inal_ui::look::Palette;
use inal_ui::motion::{Clock, Motion, springs};
use inal_ui::{Settings, TerminalColors, Theme, t};
use inal_zed::{Draft, Role, Swatch, ThemeEntry};

use crate::{keys, shells, sound};

pub enum SettingsEvent {
    OpenExtensions,
}

impl EventEmitter<SettingsEvent> for SettingsPage {}

type Setter = fn(&mut Settings, &str);

/// What a slider drags.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Drag {
    Opacity,
    Tint,
    Hue,
    Saturation,
    Lightness,
}

/// The theme being made or changed.
struct Editor {
    draft: Draft,
    /// The user theme it was opened from: saving replaces it.
    from: Option<String>,
    role: Role,
    /// Hue, saturation and lightness of the colour being edited, kept here so a grey or black does not forget its hue.
    hsl: (f32, f32, f32),
    error: Option<SharedString>,
    /// "Delete" was clicked once.
    confirm_delete: bool,
}

pub struct SettingsPage {
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
    clock: Clock,
    opened: f64,
    motions: HashMap<&'static str, Motion>,
    /// The page scrolling to a section a nav item named.
    gliding: Option<Motion>,
    /// Measured screen bounds of each settings section (reliable across all scroll containers).
    section_bounds: Vec<Rc<Cell<Option<Bounds<Pixels>>>>>,
    fonts: Vec<SharedString>,
    tracks: HashMap<Drag, Rc<Cell<Option<Bounds<Pixels>>>>>,
    dragging: Option<Drag>,
    /// The page's width last frame (the nav rail hides and rows stack when it is narrow).
    width: Rc<Cell<f32>>,
    /// The theme under the pointer, shown on the window (after a short rest) until the pointer leaves it.
    hovered: Option<SharedString>,
    preview_task: Option<Task<()>>,
    editor: Option<Editor>,
    name_input: Entity<InputState>,
    hex_input: Entity<InputState>,
    accent_input: Entity<InputState>,
    /// Texts to put in the fields at the next frame (setting one needs the window).
    pending: Vec<(Entity<InputState>, String)>,
    /// The shortcut action id currently being recorded (waiting for a keypress).
    recording: Option<&'static str>,
    /// Conflict notice shown briefly when the user assigns a key already used by another action.
    shortcut_conflict: Option<SharedString>,
    /// Status message from the last WSL shell integration install attempt.
    wsl_status: Option<(bool, SharedString)>,
    _subs: Vec<Subscription>,
}

const CONTENT_W: f32 = 720.;
const NAV_W: f32 = 196.;
/// Below this the nav rail goes.
const NAV_MIN_PAGE: f32 = 860.;
/// Below this a row's control goes under its label.
const STACK_BELOW: f32 = 620.;
const TILE_W: f32 = 156.;
/// How long the pointer rests on a theme before the window shows it.
const PREVIEW_DELAY: std::time::Duration = std::time::Duration::from_millis(380);

/// Accents offered next to the theme's own.
const ACCENTS: [u32; 9] = [0x4CC2FF, 0x2EC4B6, 0x5CCB5F, 0xF2C14E, 0xFF8C42, 0xFF5D73, 0xF06BD0, 0xA78BFA, 0xE8E8E8];

impl SettingsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("Theme name")));
        let hex_input = cx.new(|cx| InputState::new(window, cx).placeholder("#RRGGBB"));
        let accent_input = cx.new(|cx| InputState::new(window, cx).placeholder("#RRGGBB"));
        let current_accent = Settings::get(cx).accent.clone();
        accent_input.update(cx, |i, cx| i.set_value(current_accent, window, cx));
        let subs = vec![
            cx.observe_global::<Settings>(|_, cx| cx.notify()),
            cx.observe_global::<Theme>(|_, cx| cx.notify()),
            cx.observe_global::<inal_zed::ZedStore>(|_, cx| cx.notify()),
            cx.observe_global::<shells::Shells>(|_, cx| cx.notify()),
            cx.subscribe(&name_input, |this, input, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change)
                    && let Some(ed) = this.editor.as_mut()
                {
                    ed.draft.name = input.read(cx).value().to_string();
                    ed.error = None;
                    cx.notify();
                }
            }),
            cx.subscribe(&hex_input, |this, input, ev: &InputEvent, cx| {
                if !matches!(ev, InputEvent::Change) {
                    return;
                }
                let text = input.read(cx).value().to_string();
                let full = matches!(text.trim().trim_start_matches('#').len(), 6 | 8);
                if let Some(c) = inal_zed::color::parse_color(&text).filter(|_| full)
                    && let Some(ed) = this.editor.as_mut()
                {
                    ed.draft.set(ed.role, c);
                    ed.hsl = (c.h, c.s, c.l);
                    inal_zed::preview_draft(Some(&ed.draft), cx);
                    cx.notify();
                }
            }),
            cx.subscribe(&accent_input, |_, input, ev: &InputEvent, cx| {
                if !matches!(ev, InputEvent::Change) {
                    return;
                }
                let text = input.read(cx).value().trim().to_string();
                let hex = text.trim_start_matches('#');
                if text.is_empty() || (hex.len() == 6 && u32::from_str_radix(hex, 16).is_ok()) {
                    let value = if text.is_empty() { String::new() } else { format!("#{}", hex.to_uppercase()) };
                    Settings::update(cx, |s| s.accent = value);
                }
            }),
        ];
        // a theme shown for the pointer, or a draft being edited, goes when the page does
        cx.on_release(|this, cx| {
            if this.editor.is_some() {
                inal_zed::preview_draft(None, cx);
            } else if this.hovered.is_some() {
                inal_zed::preview_theme(None, cx);
            }
        })
        .detach();
        let mut clock = Clock::new();
        clock.tick(Instant::now());
        let opened = clock.now();
        Self {
            focus_handle: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            clock,
            opened,
            motions: HashMap::new(),
            gliding: None,
            section_bounds: (0..6).map(|_| Rc::new(Cell::new(None))).collect(),
            fonts: mono_fonts(cx),
            tracks: HashMap::new(),
            dragging: None,
            width: Rc::new(Cell::new(1000.)),
            hovered: None,
            preview_task: None,
            editor: None,
            name_input,
            hex_input,
            accent_input,
            pending: Vec::new(),
            recording: None,
            shortcut_conflict: None,
            wsl_status: None,
            _subs: subs,
        }
    }

    /// A spring kept per control (a pill's place, a knob's place), moved to `target`.
    fn motion(&mut self, key: &'static str, target: f32, animate: bool) -> f32 {
        let now = self.clock.now();
        let m = self.motions.entry(key).or_insert_with(|| Motion::at(springs::LIVELY, target));
        m.set_target(target, now, animate);
        m.value(now)
    }

    fn any_running(&self) -> bool {
        let now = self.clock.now();
        self.motions.values().any(|m| m.running(now)) || self.gliding.as_ref().is_some_and(|m| m.running(now))
    }

    fn set_input(&mut self, input: &Entity<InputState>, text: String, cx: &mut Context<Self>) {
        self.pending.push((input.clone(), text));
        cx.notify();
    }

    // ---- navigation ------------------------------------------------------------------------------------------------

    /// Scrolls to section `ix`, gliding there when things may move.
    fn go_to(&mut self, ix: usize, cx: &mut Context<Self>) {
        let item = self
            .section_bounds
            .get(ix)
            .and_then(|s| s.get())
            .or_else(|| self.scroll.bounds_for_item(ix));
        let Some(item) = item else { return };
        let container = self.scroll.bounds();
        let off = f32::from(self.scroll.offset().y);
        let max = f32::from(self.scroll.max_offset().y).abs();
        let target = (off - f32::from(item.top() - container.top())).clamp(-max, 0.);
        self.clock.tick(Instant::now());
        if Theme::get(cx).animate() {
            let now = self.clock.now();
            let mut m = Motion::at(springs::SMOOTH, off);
            m.set_target(target, now, true);
            self.gliding = Some(m);
        } else {
            self.gliding = None;
            self.scroll.set_offset(point(px(0.), px(target)));
        }
        cx.notify();
    }

    /// The section at the top of the view (the last one once the page is scrolled to its end).
    fn current_section(&self, count: usize) -> usize {
        if count == 0 {
            return 0;
        }
        let max = f32::from(self.scroll.max_offset().y).abs();
        if max > 1. && f32::from(self.scroll.offset().y) <= -max + 2. {
            return count - 1;
        }
        let top = self.scroll.bounds().top() + px(80.);
        (0..count)
            .rev()
            .find(|&i| {
                self.section_bounds
                    .get(i)
                    .and_then(|s| s.get())
                    .or_else(|| self.scroll.bounds_for_item(i))
                    .is_some_and(|b| b.top() <= top)
            })
            .unwrap_or(0)
    }

    // ---- sliders ---------------------------------------------------------------------------------------------------

    fn drag_to(&mut self, d: Drag, x: Pixels, cx: &mut Context<Self>) {
        let Some(b) = self.tracks.get(&d).and_then(|s| s.get()) else { return };
        let v = ((x - b.origin.x) / b.size.width).clamp(0., 1.);
        match d {
            Drag::Opacity => Settings::update(cx, |s| s.terminal_opacity = (v * 100.).round() / 100.),
            Drag::Tint => Settings::update(cx, |s| s.tint = (v * 100.).round() as i32),
            Drag::Hue | Drag::Saturation | Drag::Lightness => {
                let Some(ed) = self.editor.as_mut() else { return };
                match d {
                    Drag::Hue => ed.hsl.0 = v.min(0.999),
                    Drag::Saturation => ed.hsl.1 = v,
                    _ => ed.hsl.2 = v,
                }
                let (h, s, l) = ed.hsl;
                ed.draft.set(ed.role, hsla(h, s, l, 1.));
                let hex = inal_zed::custom::to_hex6(ed.draft.get(ed.role));
                inal_zed::preview_draft(Some(&ed.draft), cx);
                let input = self.hex_input.clone();
                self.set_input(&input, hex, cx);
            }
        }
    }

    /// A track the pointer drags. `stops` paint it as a gradient; without them the accent fills it up to the value.
    #[allow(clippy::too_many_arguments)]
    fn slider(&mut self, d: Drag, value: f32, width: Option<f32>, stops: Option<Vec<Hsla>>, knob: Hsla, dim: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = *Theme::get(cx).palette();
        let slot = self.tracks.entry(d).or_default().clone();
        let v = value.clamp(0., 1.);
        let w = width.unwrap_or_else(|| slot.get().map(|b| f32::from(b.size.width)).unwrap_or(200.));
        let track = div().absolute().left_0().right_0().top(px(8.)).h(px(6.)).rounded_full().overflow_hidden();
        let track = match stops {
            None => track.bg(p.tile_hover).child(div().h_full().w(px(w * v)).rounded_full().bg(p.accent)),
            Some(stops) => {
                // a gradient through every stop, one two-stop piece after another
                let mut t = track.flex();
                let n = stops.len().saturating_sub(1);
                for (i, pair) in stops.windows(2).enumerate() {
                    let piece = div().flex_1().h_full().bg(linear_gradient(90., linear_color_stop(pair[0], 0.), linear_color_stop(pair[1], 1.)));
                    t = t.child(piece.when(i == 0, |d| d.rounded_l_full()).when(i + 1 == n, |d| d.rounded_r_full()));
                }
                t
            }
        };
        div()
            .id(SharedString::from(format!("track-{d:?}")))
            .relative()
            .when_some(width, |e, w| e.w(px(w)).flex_none())
            .when(width.is_none(), |e| e.flex_1().min_w(px(120.)))
            .h(px(22.))
            .cursor_pointer()
            .when(dim, |e| e.opacity(0.45))
            .child(canvas(move |b, _, _| slot.set(Some(b)), |_, _, _, _| {}).absolute().inset_0())
            .child(track)
            .child(
                div()
                    .absolute()
                    .top(px(3.))
                    .left(px(w * v - 8.))
                    .size(px(16.))
                    .rounded_full()
                    .bg(knob)
                    .border_2()
                    .border_color(if p.dark { white() } else { p.card_bg })
                    .shadow(vec![BoxShadow { color: Hsla { a: 0.35, ..black() }, offset: point(px(0.), px(1.)), blur_radius: px(3.), spread_radius: px(0.), inset: false }]),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    this.dragging = Some(d);
                    this.drag_to(d, e.position.x, cx);
                }),
            )
            .into_any_element()
    }

    // ---- small controls --------------------------------------------------------------------------------------------

    fn segmented(&mut self, key: &'static str, options: &[(&'static str, &'static str)], current: &str, set: Setter, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx);
        let (p, animate) = (*theme.palette(), theme.animate());
        // each segment is as wide as its label; the pill glides to the chosen one and takes its width
        let widths: Vec<f32> = options.iter().map(|(_, l)| (l.chars().count() as f32 * 6.6 + 22.).max(44.)).collect();
        let idx = options.iter().position(|(v, _)| v.eq_ignore_ascii_case(current)).unwrap_or(0);
        let left: f32 = widths[..idx].iter().sum();
        let x = self.motion(key, left, animate);
        let w = self.motion(width_key(key), widths[idx], animate);
        let mut row = div()
            .relative()
            .flex()
            .flex_none()
            .h(px(30.))
            .p(px(2.))
            .rounded(px(8.))
            .bg(p.tile_bg)
            .border_1()
            .border_color(p.divider)
            .child(div().absolute().top(px(2.)).left(px(2. + x)).w(px(w)).h(px(24.)).rounded(px(6.)).bg(p.card_bg).border_1().border_color(Hsla { a: 0.6, ..p.accent }));
        for (i, (value, label)) in options.iter().enumerate() {
            let value = *value;
            row = row.child(
                div()
                    .id(SharedString::from(format!("{key}-{i}")))
                    .relative()
                    .w(px(widths[i]))
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .cursor_pointer()
                    .text_color(if i == idx { p.text } else { p.text_secondary })
                    .when(i != idx, |d| d.hover(|s| s.text_color(p.text)))
                    .when(i == idx, |d| d.font_weight(FontWeight::MEDIUM))
                    .child(*label)
                    .on_click(cx.listener(move |_, _, _, cx| Settings::update(cx, |s| set(s, value)))),
            );
        }
        row.into_any_element()
    }

    fn switch(&mut self, key: &'static str, on: bool, toggle: fn(&mut Settings), cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx);
        let (p, animate) = (*theme.palette(), theme.animate());
        let k = self.motion(key, if on { 1. } else { 0. }, animate);
        let t = k.clamp(0., 1.);
        div()
            .id(key)
            .relative()
            .flex_none()
            .w(px(38.))
            .h(px(22.))
            .rounded_full()
            .bg(mix(p.tile_hover, p.accent, t))
            .border_1()
            .border_color(mix(p.border, p.accent, t))
            .cursor_pointer()
            .child(
                div()
                    .absolute()
                    .top(px(2.))
                    .left(px(2. + 16. * k))
                    .size(px(16.))
                    .rounded_full()
                    .bg(mix(p.text_secondary, p.accent_text, t))
                    .shadow(vec![BoxShadow { color: Hsla { a: 0.25, ..black() }, offset: point(px(0.), px(1.)), blur_radius: px(2.), spread_radius: px(0.), inset: false }]),
            )
            .on_click(cx.listener(move |_, _, _, cx| Settings::update(cx, toggle)))
            .into_any_element()
    }

    fn stepper(&self, id: &'static str, value: String, minus: fn(&mut Settings), plus: fn(&mut Settings), cx: &mut Context<Self>) -> AnyElement {
        let p = *Theme::get(cx).palette();
        let button = |id: SharedString, glyph: IconName, f: fn(&mut Settings), cx: &mut Context<Self>| {
            div()
                .id(id)
                .size(px(26.))
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .active(|s| s.bg(p.pressed))
                .child(icon(glyph, px(13.), p.text_secondary))
                .on_click(cx.listener(move |_, _, _, cx| Settings::update(cx, f)))
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .p(px(2.))
            .rounded(px(8.))
            .bg(p.tile_bg)
            .border_1()
            .border_color(p.divider)
            .child(button(format!("{id}-minus").into(), IconName::Minus, minus, cx))
            .child(div().w(px(54.)).text_center().text_sm().font_weight(FontWeight::MEDIUM).child(value))
            .child(button(format!("{id}-plus").into(), IconName::Plus, plus, cx))
            .into_any_element()
    }

    fn chips(&self, items: Vec<Chip>, cx: &mut Context<Self>) -> AnyElement {
        let p = *Theme::get(cx).palette();
        let mut wrap = div().flex().flex_wrap().gap(px(6.)).max_w(px(440.));
        for (i, chip) in items.into_iter().enumerate() {
            let Chip { label, selected, font, run } = chip;
            wrap = wrap.child(
                div()
                    .id(("chip", i))
                    .h(px(28.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .rounded(px(7.))
                    .border_1()
                    .text_xs()
                    .cursor_pointer()
                    .when(selected, |d| d.bg(Hsla { a: 0.14, ..p.accent }).border_color(Hsla { a: 0.7, ..p.accent }).text_color(p.text))
                    .when(!selected, |d| d.bg(p.tile_bg).border_color(p.divider).text_color(p.text_secondary).hover(|s| s.bg(p.tile_hover).text_color(p.text)))
                    .when_some(font, |d, f| d.font_family(f).text_sm())
                    .child(label)
                    .on_click(move |_, _, cx| run(cx)),
            );
        }
        wrap.into_any_element()
    }

    /// A text field in the page's look.
    fn field(&self, input: &Entity<InputState>, width: f32, mono: Option<SharedString>, p: &Palette) -> AnyElement {
        div()
            .w(px(width))
            .h(px(30.))
            .flex()
            .flex_none()
            .items_center()
            .px(px(6.))
            .rounded(px(7.))
            .bg(p.tile_bg)
            .border_1()
            .border_color(p.divider)
            .text_sm()
            .when_some(mono, |d, f| d.font_family(f))
            .child(div().flex_1().child(Input::new(input).appearance(false).bordered(false).focus_bordered(false)))
            .into_any_element()
    }

    // ---- the specimen ----------------------------------------------------------------------------------------------

    /// A small terminal in the terminal's real font, colours, cursor and opacity.
    fn specimen(&self, now: f64, animate: bool, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        let p = *theme.palette();
        let s = Settings::get(cx);
        let t = theme.terminal;
        let mono = theme.fonts.mono_family.clone();
        let size = s.font_size.clamp(9., 20.);
        let line = (size * s.line_height).round();
        let a = t.ansi;
        let span = |text: &'static str, c: Hsla| div().flex_none().text_color(c).child(text);
        let line_div = || div().flex().h(px(line)).items_center().whitespace_nowrap();
        let cursor = {
            let base = div().flex_none().relative().w(px((size * 0.6).round())).h(px(line));
            match s.cursor_style.as_str() {
                "block" => base.bg(t.cursor),
                "underline" => base.child(div().absolute().left_0().right_0().bottom(px(1.)).h(px(2.)).bg(t.cursor)),
                _ => base.child(div().absolute().left_0().top(px(2.)).bottom(px(2.)).w(px(2.)).bg(t.cursor)),
            }
        };
        let prompt = |cmd: &'static str| {
            line_div()
                .child(span("~\\code\\", t.dim_foreground))
                .child(span("inalterm", a[6]))
                .child(span(" on ", t.dim_foreground))
                .child(span("main", a[5]))
                .child(span(" ❯ ", p.accent))
                .child(span(cmd, t.foreground))
        };
        // the one entrance on the page: the specimen settles in when the page opens
        let since = (now - self.opened).max(0.);
        let v = if animate { springs::SMOOTH.eval(0., 0., 1., since).0 as f32 } else { 1. };
        let ansi_row = |from: usize| div().flex().gap(px(3.)).children((from..from + 8).map(|i| div().w(px(14.)).h(px(8.)).rounded(px(2.)).bg(a[i])));
        div()
            .relative()
            .top(px((1. - v) * 10.))
            .opacity(v.clamp(0., 1.))
            .w_full()
            .rounded(px(10.))
            .overflow_hidden()
            .border_1()
            .border_color(p.border)
            .bg(theme.terminal_background())
            .child(
                div()
                    .px(px(16.))
                    .py(px(12.))
                    .flex()
                    .flex_col()
                    .font_family(mono)
                    .text_size(px(size))
                    .line_height(px(line))
                    .text_color(t.foreground)
                    .child(prompt("cargo test"))
                    .child(line_div().child(span("   Compiling ", a[2])).child(span("inal-term v0.4.2", t.foreground)))
                    .child(line_div().child(span("warning", a[3])).child(span(": unused variable ", t.foreground)).child(span("`cols`", a[11])))
                    .child(
                        line_div()
                            .child(span("test result: ", t.foreground))
                            .child(span("ok", a[2]))
                            .child(span(". 70 passed; ", t.foreground))
                            .child(span("1 failed", a[1])),
                    )
                    .child(
                        line_div()
                            .child(span("selected ", t.dim_foreground))
                            .child(div().flex_none().bg(t.selection).text_color(t.foreground).child("text looks like this"))
                            .child(span(", links ", t.dim_foreground))
                            .child(div().flex_none().text_color(a[4]).underline().child("https://zed.dev")),
                    )
                    .child(prompt("").child(cursor)),
            )
            .child(div().absolute().right(px(12.)).bottom(px(10.)).flex().flex_col().gap(px(3.)).child(ansi_row(0)).child(ansi_row(8)))
            .into_any_element()
    }

    // ---- themes ----------------------------------------------------------------------------------------------------

    fn hover_theme(&mut self, name: SharedString, on: bool, cx: &mut Context<Self>) {
        if self.editor.is_some() {
            return;
        }
        if on {
            // a pointer passing over the tiles doesn't flash every theme: it has to rest on one
            self.hovered = Some(name.clone());
            self.preview_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(PREVIEW_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    if this.hovered.as_ref() == Some(&name) {
                        inal_zed::preview_theme(Some(&name), cx);
                    }
                });
            }));
        } else if self.hovered.as_ref() == Some(&name) {
            self.hovered = None;
            self.preview_task = None;
            inal_zed::preview_theme(None, cx);
        }
    }

    fn tile(&self, name: SharedString, label: SharedString, sw: &Swatch, selected: bool, user: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx);
        let p = *theme.palette();
        let mono = theme.fonts.mono_family.clone();
        let group: SharedString = format!("tile-{name}").into();
        let (hover_name, click_name, edit_name) = (name.clone(), name.clone(), name.clone());
        div()
            .id(SharedString::from(format!("theme-{name}")))
            .group(group.clone())
            .w(px(TILE_W))
            .flex()
            .flex_col()
            .gap(px(6.))
            .cursor_pointer()
            .child(
                div()
                    .relative()
                    .h(px(88.))
                    .p(px(2.))
                    .rounded(px(9.))
                    .border_2()
                    .border_color(if selected { p.accent } else { Hsla { a: 0., ..p.accent } })
                    .child(div().size_full().rounded(px(6.)).border_1().border_color(p.border).child(inal_zed::theme_thumb(sw, mono, 5.)))
                    .when(user, |d| {
                        d.child(
                            div()
                                .id(SharedString::from(format!("edit-{name}")))
                                .absolute()
                                .top(px(8.))
                                .right(px(8.))
                                .size(px(24.))
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(p.card_bg)
                                .border_1()
                                .border_color(p.border)
                                .opacity(0.)
                                .group_hover(group.clone(), |s| s.opacity(1.))
                                .hover(|s| s.bg(p.tile_hover))
                                .child(icon(IconName::PencilLine, px(12.), p.text))
                                .tooltip(|window, cx| inal_ui::widgets::tooltip(t!("Edit theme").into(), None, window, cx))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.open_editor(Some(edit_name.to_string()), window, cx);
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .px(px(4.))
                    .text_xs()
                    .text_color(if selected { p.text } else { p.text_secondary })
                    .when(selected, |d| d.font_weight(FontWeight::MEDIUM))
                    .group_hover(group, |s| s.text_color(p.text))
                    .truncate()
                    .child(label),
            )
            .on_hover(cx.listener(move |this, on: &bool, _, cx| this.hover_theme(hover_name.clone(), *on, cx)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.hovered = None;
                this.preview_task = None;
                inal_zed::apply_theme(&click_name, cx);
            }))
            .into_any_element()
    }

    fn new_tile(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = *Theme::get(cx).palette();
        div()
            .id("new-theme")
            .w(px(TILE_W))
            .h(px(88.))
            .rounded(px(9.))
            .border_1()
            .border_color(p.border)
            .bg(p.tile_bg)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .cursor_pointer()
            .text_xs()
            .text_color(p.text_secondary)
            .hover(|s| s.bg(p.tile_hover).text_color(p.text).border_color(Hsla { a: 0.6, ..p.accent }))
            .child(icon(IconName::Plus, px(16.), p.accent))
            .child(t!("New theme"))
            .on_click(cx.listener(|this, _, window, cx| this.open_editor(None, window, cx)))
            .into_any_element()
    }

    fn gallery(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = *Theme::get(cx).palette();
        let applied = inal_zed::applied_theme(cx);
        let themes = inal_zed::installed_themes(cx);
        let group = |title: &'static str, tiles: Vec<AnyElement>| {
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(div().text_xs().text_color(p.text_tertiary).child(title))
                .child(div().flex().flex_wrap().gap(px(14.)).children(tiles))
        };
        let tile_of = |this: &Self, e: &ThemeEntry, cx: &mut Context<Self>| this.tile(e.name.clone(), e.name.clone(), &e.swatch, e.applied, e.is_user(), cx);

        let base = base_swatch(cx);
        let mut yours = vec![self.tile("".into(), t!("rustyfiles' look").into(), &base, applied.is_empty(), false, cx)];
        for e in themes.iter().filter(|e| e.is_user()) {
            yours.push(tile_of(self, e, cx));
        }
        yours.push(self.new_tile(cx));
        let builtin: Vec<AnyElement> = themes.iter().filter(|e| e.builtin).map(|e| tile_of(self, e, cx)).collect();
        let extensions: Vec<AnyElement> = themes.iter().filter(|e| !e.builtin && !e.is_user()).map(|e| tile_of(self, e, cx)).collect();
        let has_extensions = !extensions.is_empty();
        div()
            .flex()
            .flex_col()
            .gap(px(22.))
            .child(group(t!("Yours"), yours))
            .child(group(t!("Built in"), builtin))
            .when(has_extensions, |d| d.child(group(t!("From extensions"), extensions)))
            .child(
                div()
                    .id("more-themes")
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_sm()
                    .text_color(p.accent)
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .child(icon(IconName::Puzzle, px(14.), p.accent))
                    .child(t!("Get more themes from Zed's library"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::OpenExtensions))),
            )
            .into_any_element()
    }

    // ---- the theme editor ------------------------------------------------------------------------------------------

    fn open_editor(&mut self, from: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.hovered.take().is_some() {
            inal_zed::preview_theme(None, cx);
        }
        let draft = match from.as_deref().and_then(|n| inal_zed::draft_of(n, cx)) {
            Some(d) => d,
            None => {
                let mut d = Draft::from_look(Theme::get(cx));
                d.name = inal_zed::free_name(t!("My theme"), None, cx);
                d
            }
        };
        let role = Role::Window;
        let c = draft.get(role);
        let name = draft.name.clone();
        let hex = inal_zed::custom::to_hex6(c);
        inal_zed::preview_draft(Some(&draft), cx);
        self.editor = Some(Editor { draft, from, role, hsl: (c.h, c.s, c.l), error: None, confirm_delete: false });
        self.name_input.update(cx, |i, cx| i.set_value(name, window, cx));
        self.hex_input.update(cx, |i, cx| i.set_value(hex, window, cx));
        self.go_to(0, cx);
        cx.notify();
    }

    fn close_editor(&mut self, cx: &mut Context<Self>) {
        if self.editor.take().is_some() {
            inal_zed::preview_draft(None, cx);
        }
        cx.notify();
    }

    fn pick_role(&mut self, role: Role, cx: &mut Context<Self>) {
        let Some(ed) = self.editor.as_mut() else { return };
        ed.role = role;
        let c = ed.draft.get(role);
        ed.hsl = (c.h, c.s, c.l);
        let hex = inal_zed::custom::to_hex6(c);
        let input = self.hex_input.clone();
        self.set_input(&input, hex, cx);
    }

    fn save_editor(&mut self, cx: &mut Context<Self>) {
        let Some(ed) = self.editor.as_ref() else { return };
        let (draft, from) = (ed.draft.clone(), ed.from.clone());
        match inal_zed::save_user_theme(&draft, from.as_deref(), cx) {
            Ok(_) => self.editor = None,
            Err(e) => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.error = Some(format!("{} {e}", t!("The theme could not be saved:")).into());
                }
            }
        }
        cx.notify();
    }

    fn delete_editing(&mut self, cx: &mut Context<Self>) {
        let Some(ed) = self.editor.as_mut() else { return };
        let Some(name) = ed.from.clone() else { return };
        if !ed.confirm_delete {
            ed.confirm_delete = true;
            cx.notify();
            return;
        }
        self.editor = None;
        inal_zed::preview_draft(None, cx);
        inal_zed::delete_user_theme(&name, cx);
        cx.notify();
    }

    fn editor_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx);
        let p = *theme.palette();
        let mono = theme.fonts.mono_family.clone();
        let Some(ed) = self.editor.as_ref() else { return div().into_any_element() };
        let (draft, role, (h, s, l)) = (ed.draft.clone(), ed.role, ed.hsl);
        let (from, error, confirm) = (ed.from.clone(), ed.error.clone(), ed.confirm_delete);
        let current = draft.get(role);

        let role_row = |r: Role, label: &'static str, cx: &mut Context<Self>| {
            let c = draft.get(r);
            let on = r == role;
            div()
                .id(SharedString::from(format!("role-{r:?}")))
                .h(px(30.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(10.))
                .rounded(px(6.))
                .cursor_pointer()
                .when(on, |d| d.bg(p.selection))
                .when(!on, |d| d.hover(|s| s.bg(p.hover)))
                .child(div().size(px(16.)).rounded(px(4.)).bg(c).border_1().border_color(if on { p.accent } else { p.border }))
                .child(div().flex_1().text_sm().text_color(if on { p.text } else { p.text_secondary }).child(label))
                .child(div().text_xs().font_family(mono.clone()).text_color(p.text_tertiary).child(inal_zed::custom::to_hex6(c)))
                .on_click(cx.listener(move |this, _, _, cx| this.pick_role(r, cx)))
        };
        let names: [&'static str; 6] = [t!("Background"), t!("Panels"), t!("Text"), t!("Muted text"), t!("Accent"), t!("Lines")];
        let term_names: [&'static str; 4] = [t!("Background"), t!("Text"), t!("Cursor"), t!("Selection")];
        let mut window_roles = div().flex().flex_col().gap(px(1.));
        for (r, n) in Role::WINDOW.into_iter().zip(names) {
            window_roles = window_roles.child(role_row(r, n, cx));
        }
        let mut term_roles = div().flex().flex_col().gap(px(1.));
        for (r, n) in Role::TERMINAL.into_iter().zip(term_names) {
            term_roles = term_roles.child(role_row(r, n, cx));
        }
        let ansi_names = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];
        let ansi = |from: u8, cx: &mut Context<Self>| {
            div().flex().gap(px(4.)).children((from..from + 8).map(|i| {
                let r = Role::Ansi(i);
                let on = r == role;
                let name: SharedString = format!("{}{}", if i >= 8 { "bright " } else { "" }, ansi_names[usize::from(i % 8)]).into();
                div()
                    .id(SharedString::from(format!("ansi-{i}")))
                    .size(px(24.))
                    .rounded(px(5.))
                    .bg(draft.get(r))
                    .border_2()
                    .border_color(if on { p.accent } else { p.border })
                    .cursor_pointer()
                    .tooltip(move |window, cx| inal_ui::widgets::tooltip(name.clone(), None, window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_role(r, cx)))
            }))
        };
        let ansi_normal = ansi(0, cx);
        let ansi_bright = ansi(8, cx);

        let hue_stops: Vec<Hsla> = (0..=6).map(|i| hsla((i as f32 / 6.).min(0.999), 1., 0.5, 1.)).collect();
        let sat_stops = vec![hsla(h, 0., l, 1.), hsla(h, 1., l, 1.)];
        let light_stops = vec![hsla(h, s, 0., 1.), hsla(h, s, 0.5, 1.), hsla(h, s, 1., 1.)];
        let hue = self.slider(Drag::Hue, h, None, Some(hue_stops), hsla(h, 1., 0.5, 1.), false, cx);
        let sat = self.slider(Drag::Saturation, s, None, Some(sat_stops), current, false, cx);
        let light = self.slider(Drag::Lightness, l, None, Some(light_stops), current, false, cx);
        let slider_row =
            |label: &'static str, el: AnyElement| div().flex().items_center().gap(px(12.)).child(div().w(px(76.)).flex_none().text_xs().text_color(p.text_secondary).child(label)).child(el);
        let contrast = contrast_of(&draft, role).map(|(ratio, against)| {
            let low = ratio < 3.0;
            let note = if low { format!(" ({})", t!("hard to read")) } else { String::new() };
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .text_xs()
                .text_color(if low { p.danger } else { p.text_tertiary })
                .child(div().size(px(10.)).rounded(px(3.)).bg(against).border_1().border_color(p.border))
                .child(format!("{} {ratio:.1} : 1{note}", t!("Contrast")))
        });
        let hex_field = self.field(&self.hex_input, 110., Some(mono.clone()), &p);
        let name_field = self.field(&self.name_input, 240., None, &p);
        let button = |id: &'static str, label: &'static str, primary: bool| {
            div()
                .id(id)
                .h(px(30.))
                .px(px(14.))
                .flex()
                .items_center()
                .rounded(px(7.))
                .text_sm()
                .cursor_pointer()
                .when(primary, |d| d.bg(p.accent).text_color(p.accent_text).font_weight(FontWeight::MEDIUM).hover(|s| s.opacity(0.9)))
                .when(!primary, |d| d.border_1().border_color(p.border).text_color(p.text).hover(|s| s.bg(p.hover)))
                .child(label)
        };
        let small_title = |text: &'static str| div().px(px(8.)).pt(px(6.)).text_xs().text_color(p.text_tertiary).child(text);

        div()
            .flex()
            .flex_col()
            .rounded(px(10.))
            .border_1()
            .border_color(p.border)
            .bg(p.card_bg)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.))
                    .px(px(14.))
                    .py(px(12.))
                    .border_b_1()
                    .border_color(p.divider)
                    .child(name_field)
                    .child(div().flex_1())
                    .when(from.is_some(), |d| {
                        d.child(
                            div()
                                .id("delete-theme")
                                .h(px(30.))
                                .px(px(10.))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .rounded(px(7.))
                                .text_sm()
                                .cursor_pointer()
                                .text_color(p.danger)
                                .hover(|s| s.bg(p.hover))
                                .child(icon(IconName::Trash, px(13.), p.danger))
                                .child(if confirm { t!("Click again to delete") } else { t!("Delete") })
                                .on_click(cx.listener(|this, _, _, cx| this.delete_editing(cx))),
                        )
                    })
                    .child(button("discard-theme", t!("Cancel"), false).on_click(cx.listener(|this, _, _, cx| this.close_editor(cx))))
                    .child(button("save-theme", t!("Save theme"), true).on_click(cx.listener(|this, _, _, cx| this.save_editor(cx)))),
            )
            .when_some(error, |d, e| d.child(div().px(px(14.)).pt(px(10.)).text_xs().text_color(p.danger).child(e)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(24.))
                    .p(px(12.))
                    .child(
                        div()
                            .w(px(256.))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(small_title(t!("Window")))
                            .child(window_roles)
                            .child(small_title(t!("Terminal")))
                            .child(term_roles)
                            .child(small_title(t!("ANSI colours, normal and bright")))
                            .child(div().px(px(8.)).pt(px(2.)).flex().flex_col().gap(px(4.)).child(ansi_normal).child(ansi_bright)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(260.))
                            .pt(px(6.))
                            .flex()
                            .flex_col()
                            .gap(px(14.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(12.))
                                    .child(div().size(px(44.)).rounded(px(9.)).bg(current).border_1().border_color(p.border))
                                    .child(hex_field),
                            )
                            .child(slider_row(t!("Hue"), hue))
                            .child(slider_row(t!("Saturation"), sat))
                            .child(slider_row(t!("Lightness"), light))
                            .when_some(contrast, |d, c| d.child(c))
                            .child(
                                div()
                                    .pt(px(4.))
                                    .text_xs()
                                    .text_color(p.text_tertiary)
                                    .child(t!("Saved as a Zed theme file in the themes folder: share it, or open it in Zed.")),
                            ),
                    ),
            )
            .into_any_element()
    }

    // ---- rows ------------------------------------------------------------------------------------------------------

    fn accent_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx);
        let p = *theme.palette();
        let mono = theme.fonts.mono_family.clone();
        let own = Settings::get(cx).accent_color();
        let mut row = div().flex().flex_wrap().items_center().gap(px(6.)).max_w(px(440.));
        row = row.child(
            div()
                .id("accent-theme")
                .h(px(26.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(13.))
                .border_1()
                .border_color(if own.is_none() { Hsla { a: 0.7, ..p.accent } } else { p.divider })
                .bg(if own.is_none() { Hsla { a: 0.14, ..p.accent } } else { p.tile_bg })
                .text_xs()
                .text_color(if own.is_none() { p.text } else { p.text_secondary })
                .cursor_pointer()
                .hover(|s| s.text_color(p.text))
                .child(t!("The theme's"))
                .on_click(cx.listener(|this, _, _, cx| {
                    let input = this.accent_input.clone();
                    this.set_input(&input, String::new(), cx);
                    Settings::update(cx, |s| s.accent.clear());
                })),
        );
        for c in ACCENTS {
            let on = own == Some(c);
            row = row.child(
                div()
                    .id(("accent", c))
                    .size(px(26.))
                    .rounded_full()
                    .border_2()
                    .border_color(if on { p.text } else { Hsla { a: 0., ..p.text } })
                    .p(px(2.))
                    .cursor_pointer()
                    .child(div().size_full().rounded_full().bg(rgb(c)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let hex = format!("#{c:06X}");
                        let input = this.accent_input.clone();
                        this.set_input(&input, hex.clone(), cx);
                        Settings::update(cx, |s| s.accent = hex);
                    })),
            );
        }
        row.child(self.field(&self.accent_input, 96., Some(mono), &p)).into_any_element()
    }

    fn on_key_down(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.recording else { return };
        let ks = &e.keystroke;
        let m = ks.modifiers;
        let plain = !m.control && !m.alt && !m.shift && !m.platform;
        if plain && ks.key == "escape" {
            self.recording = None;
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if plain && matches!(ks.key.as_str(), "backspace" | "delete") {
            Settings::update(cx, |s| {
                s.keybindings.insert(id.into(), String::new());
            });
            self.recording = None;
            self.shortcut_conflict = None;
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let Some(key) = keys::format_keystroke(ks) else {
            cx.stop_propagation();
            return;
        };
        let default_key = keys::SPECS.iter().find(|s| s.id == id).map(|s| s.default_key).unwrap_or("");
        let conflict = keys::find_conflict(id, &key, Settings::get(cx)).map(|c| {
            SharedString::from(inal_ui::i18n::fill(
                t!("Also used by \"{action}\""),
                &[("action", inal_ui::i18n::tr(c.label))],
            ))
        });
        Settings::update(cx, |s| {
            if key.eq_ignore_ascii_case(default_key) {
                s.keybindings.remove(id);
            } else {
                s.keybindings.insert(id.into(), key.clone());
            }
        });
        self.recording = None;
        self.shortcut_conflict = conflict;
        cx.stop_propagation();
        cx.notify();
    }

    fn shortcuts_rows(&self, s: &Settings, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut rows = Vec::with_capacity(keys::SPECS.len() + 2);
        let any_custom = !s.keybindings.is_empty();
        if self.shortcut_conflict.is_some() || any_custom {
            rows.push(
                div()
                    .pb(px(10.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.danger)
                            .when_some(self.shortcut_conflict.clone(), |d, msg| d.child(msg)),
                    )
                    .when(any_custom, |d| {
                        d.child(
                            div()
                                .id("shortcuts-reset-all")
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(6.))
                                .bg(p.tile_bg)
                                .border_1()
                                .border_color(p.divider)
                                .text_xs()
                                .text_color(p.text_secondary)
                                .cursor_pointer()
                                .hover(|st| st.bg(p.hover).text_color(p.text))
                                .child(t!("Reset all"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.recording = None;
                                    this.shortcut_conflict = None;
                                    Settings::update(cx, |s| s.keybindings.clear());
                                    cx.notify();
                                })),
                        )
                    })
                    .into_any_element(),
            );
        }
        for (idx, spec) in keys::SPECS.iter().enumerate() {
            let id = spec.id;
            let is_rec = self.recording == Some(id);
            let current = keys::effective_key(id, s);
            let customized = keys::is_customized(id, s);
            let key_pill: AnyElement = if is_rec {
                div()
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(6.))
                    .bg(Hsla { a: 0.16, ..p.accent })
                    .border_1()
                    .border_color(p.accent)
                    .text_xs()
                    .text_color(p.accent)
                    .child(t!("Press keys… (Esc cancels, Backspace clears)"))
                    .into_any_element()
            } else {
                let label: AnyElement = match current {
                    Some(k) => inal_ui::widgets::kbd_hint(&k).into_any_element(),
                    None => div().text_xs().text_color(p.text_tertiary).child(t!("Unbound")).into_any_element(),
                };
                div()
                    .id(("shortcut-btn", idx))
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(6.))
                    .bg(p.tile_bg)
                    .border_1()
                    .border_color(if customized { Hsla { a: 0.55, ..p.accent } } else { p.divider })
                    .cursor_pointer()
                    .hover(|st| st.bg(p.hover).border_color(p.accent))
                    .child(label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.recording = Some(id);
                        this.shortcut_conflict = None;
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .into_any_element()
            };
            let reset_btn = customized.then(|| {
                div()
                    .id(("shortcut-reset", idx))
                    .size(px(26.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|st| st.bg(p.hover))
                    .tooltip(|window, cx| inal_ui::widgets::tooltip(t!("Reset to default").into(), None, window, cx))
                    .child(icon(IconName::RotateCcw, px(12.), p.text_tertiary))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.recording == Some(id) {
                            this.recording = None;
                        }
                        this.shortcut_conflict = None;
                        Settings::update(cx, |s| {
                            s.keybindings.remove(id);
                        });
                        cx.notify();
                    }))
            });
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(16.))
                    .py(px(9.))
                    .border_t_1()
                    .border_color(p.divider)
                    .child(div().text_sm().text_color(p.text).child(inal_ui::i18n::tr(spec.label)))
                    .child(div().flex().items_center().gap(px(6.)).child(key_pill).when_some(reset_btn, |d, b| d.child(b)))
                    .into_any_element(),
            );
        }
        rows
    }

    fn row(&self, label: &'static str, hint: Option<&'static str>, control: AnyElement, stack: bool, p: &Palette) -> AnyElement {
        div()
            .flex()
            .when(stack, |d| d.flex_col().items_start().gap(px(10.)))
            .when(!stack, |d| d.items_center().justify_between().gap(px(24.)))
            .py(px(13.))
            .border_t_1()
            .border_color(p.divider)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .when(!stack, |d| d.w(px(220.)).flex_none())
                    .child(div().text_sm().text_color(p.text).child(label))
                    .when_some(hint, |d, h| d.child(div().text_xs().text_color(p.text_tertiary).child(h))),
            )
            .child(div().when(!stack, |d| d.flex_1().min_w_0().flex().justify_end()).child(control))
            .into_any_element()
    }
}

/// The key of a segmented control's pill width (a second spring next to its place).
fn width_key(key: &'static str) -> &'static str {
    match key {
        "theme" => "theme-w",
        "backdrop" => "backdrop-w",
        "animations" => "animations-w",
        "cursor" => "cursor-w",
        "scrollback" => "scrollback-w",
        "sound" => "sound-w",
        "language" => "language-w",
        _ => "other-w",
    }
}

struct Chip {
    label: SharedString,
    selected: bool,
    font: Option<SharedString>,
    run: Rc<dyn Fn(&mut App)>,
}

fn chip(label: impl Into<SharedString>, selected: bool, run: impl Fn(&mut App) + 'static) -> Chip {
    Chip { label: label.into(), selected, font: None, run: Rc::new(run) }
}

fn mix(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (a.to_rgb(), b.to_rgb());
    let l = |x: f32, y: f32| x + (y - x) * t;
    Rgba { r: l(a.r, b.r), g: l(a.g, b.g), b: l(a.b, b.b), a: l(a.a, b.a) }.into()
}

/// How a role's colour reads against what it sits on (or what sits on it): the WCAG ratio and the other colour.
fn contrast_of(d: &Draft, role: Role) -> Option<(f32, Hsla)> {
    let other = match role {
        Role::Window | Role::Panel => d.text,
        Role::Text | Role::Muted | Role::Accent => d.window,
        Role::TerminalBackground => d.terminal_fg,
        Role::TerminalText | Role::Cursor | Role::Ansi(_) => d.terminal_bg,
        Role::Line | Role::Selection => return None,
    };
    let (a, b) = (inal_ui::theme::luminance(d.get(role)), inal_ui::theme::luminance(other));
    let (hi, lo) = if a > b { (a, b) } else { (b, a) };
    Some(((hi + 0.05) / (lo + 0.05), other))
}

/// The preview colours of rustyfiles' own look (what shows with no theme applied).
fn base_swatch(cx: &App) -> Swatch {
    let theme = Theme::get(cx);
    let look = inal_ui::look::resolve(&theme.sources, &Settings::get(cx).overrides(), theme.system_dark);
    let p = look.palette;
    let t = TerminalColors::for_palette(&p);
    let solid = |c: Hsla| Hsla { a: 1., ..c };
    let background = if p.window_bg.a < 0.5 { t.background } else { solid(p.window_bg) };
    Swatch {
        background,
        surface: solid(p.card_bg),
        text: p.text,
        muted: p.text_secondary,
        accent: p.accent,
        border: p.border,
        terminal_bg: t.background,
        terminal_fg: t.foreground,
        ansi: [t.ansi[1], t.ansi[2], t.ansi[3], t.ansi[4], t.ansi[5], t.ansi[6]],
        dark: p.dark,
    }
}

/// The monospace families installed here, best known first (each chip is drawn in its own font).
fn mono_fonts(cx: &App) -> Vec<SharedString> {
    const KNOWN: &[&str] = &[
        "Cascadia Mono", "Cascadia Code", "Consolas", "JetBrains Mono", "Fira Code", "Fira Mono", "Iosevka", "Hack",
        "Source Code Pro", "IBM Plex Mono", "Ubuntu Mono", "Roboto Mono", "Inconsolata", "Victor Mono", "Monaspace Neon",
        "Geist Mono", "Lucida Console", "Courier New",
    ];
    let all = cx.text_system().all_font_names();
    let mut out: Vec<SharedString> = KNOWN.iter().filter(|k| all.iter().any(|a| a == *k)).map(|k| SharedString::from(*k)).collect();
    for name in &all {
        let l = name.to_lowercase();
        let mono = l.contains(" mono") || l.ends_with(" code") || l.contains("nerd font mono") || l.contains("nf mono");
        if mono && !out.iter().any(|o| o.as_ref() == name) && out.len() < 24 {
            out.push(name.clone().into());
        }
    }
    let current = Settings::get(cx).font_family.clone();
    if !out.iter().any(|o| o.as_ref() == current) {
        out.insert(0, current.into());
    }
    out
}

impl Focusable for SettingsPage {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SettingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.clock.tick(Instant::now());
        let now = self.clock.now();
        for (input, text) in std::mem::take(&mut self.pending) {
            input.update(cx, |i, cx| i.set_value(text, window, cx));
        }
        let theme = Theme::get(cx);
        let p = *theme.palette();
        let animate = theme.animate();
        let see_through = theme.see_through();
        let rf_tint = theme.sources.rf.hg[4];
        let s = Settings::get(cx).clone();
        let page_w = self.width.get();
        let stack = page_w < STACK_BELOW;
        let show_nav = page_w >= NAV_MIN_PAGE;

        if let Some(m) = &self.gliding {
            self.scroll.set_offset(point(px(0.), px(m.value(now))));
            if !m.running(now) {
                self.gliding = None;
            }
        }

        // ---- look ----
        let specimen = self.specimen(now, animate, cx);
        let themes = if self.editor.is_some() { self.editor_view(cx) } else { self.gallery(cx) };
        let mode = self.segmented(
            "theme",
            &[("inherit", t!("Default")), ("system", t!("System")), ("light", t!("Light")), ("dark", t!("Dark")), ("black", t!("Black"))],
            &s.theme,
            |s, v| s.theme = v.into(),
            cx,
        );
        let backdrop = self.segmented(
            "backdrop",
            &[("inherit", t!("Default")), ("glass", t!("HyperGlass")), ("mica", t!("Mica")), ("acrylic", t!("Acrylic")), ("solid", t!("Solid"))],
            &s.backdrop,
            |s, v| s.backdrop = v.into(),
            cx,
        );
        let own_tint = s.own_tint();
        let tint_value = own_tint.unwrap_or(rf_tint);
        let tint_slider = self.slider(Drag::Tint, f32::from(tint_value) / 100., Some(200.), None, p.accent, !see_through, cx);
        let tint = div()
            .flex()
            .items_center()
            .gap(px(12.))
            .child(tint_slider)
            .child(div().w(px(28.)).text_sm().text_color(p.text_secondary).child(format!("{tint_value}")))
            .child(
                div()
                    .id("tint-follow")
                    .w(px(112.))
                    .text_xs()
                    .text_color(if own_tint.is_some() { p.accent } else { p.text_tertiary })
                    .when(own_tint.is_some(), |d| d.cursor_pointer().hover(|s| s.underline()))
                    .child(if own_tint.is_some() { t!("Reset to default") } else { t!("Default") })
                    .on_click(cx.listener(|_, _, _, cx| Settings::update(cx, |s| s.tint = -1))),
            )
            .into_any_element();
        let opacity_slider = self.slider(Drag::Opacity, s.terminal_opacity, Some(200.), None, p.accent, !see_through, cx);
        let opacity = div()
            .flex()
            .items_center()
            .gap(px(12.))
            .child(opacity_slider)
            .child(div().w(px(152.)).text_sm().text_color(p.text_secondary).child(format!("{:.0}%", s.terminal_opacity * 100.)))
            .into_any_element();
        let accent = self.accent_row(cx);
        let mut icon_chips = vec![chip(t!("Built-in"), s.zed_icon_theme.is_empty(), |cx| inal_zed::apply_icon_theme("", cx))];
        for e in inal_zed::installed_icon_themes(cx) {
            let name = e.name.to_string();
            icon_chips.push(chip(e.name.clone(), e.applied, move |cx| inal_zed::apply_icon_theme(&name, cx)));
        }
        let icon_chips = self.chips(icon_chips, cx);
        let animations = self.segmented(
            "animations",
            &[("inherit", t!("Default")), ("on", t!("On")), ("system", t!("Follow Windows")), ("off", t!("Off"))],
            &s.animations,
            |s, v| s.animations = v.into(),
            cx,
        );

        // ---- terminal ----
        let mut font_chips = Vec::new();
        for f in self.fonts.clone() {
            let name = f.to_string();
            let mut c = chip(f.clone(), s.font_family.eq_ignore_ascii_case(&f), move |cx| {
                let name = name.clone();
                Settings::update(cx, |s| s.font_family = name)
            });
            c.font = Some(f);
            font_chips.push(c);
        }
        let font_chips = self.chips(font_chips, cx);
        let font_size = self.stepper("font-size", format!("{}", s.font_size), |s| s.font_size = (s.font_size - 1.).round(), |s| s.font_size = (s.font_size + 1.).round(), cx);
        let line_height = self.stepper(
            "line-height",
            format!("{:.2}", s.line_height),
            |s| s.line_height = ((s.line_height - 0.05) * 100.).round() / 100.,
            |s| s.line_height = ((s.line_height + 0.05) * 100.).round() / 100.,
            cx,
        );
        let cursor = self.segmented(
            "cursor",
            &[("bar", t!("Bar")), ("block", t!("Block")), ("underline", t!("Underline"))],
            &s.cursor_style,
            |s, v| s.cursor_style = v.into(),
            cx,
        );
        let blink = self.switch("blink", s.cursor_blink, |s| s.cursor_blink = !s.cursor_blink, cx);
        let copy_on_select = self.switch("copy-on-select", s.copy_on_select, |s| s.copy_on_select = !s.copy_on_select, cx);
        let right_click_menu = self.switch("right-click-menu", s.right_click_menu, |s| s.right_click_menu = !s.right_click_menu, cx);
        let confirm_close = self.switch("confirm-close", s.confirm_close_busy, |s| s.confirm_close_busy = !s.confirm_close_busy, cx);
        let confirm_paste = self.switch("confirm-paste", s.confirm_multiline_paste, |s| s.confirm_multiline_paste = !s.confirm_multiline_paste, cx);
        let mut shell_chips = vec![chip(t!("Automatic"), s.default_shell.is_empty(), |cx| Settings::update(cx, |s| s.default_shell.clear()))];
        for sh in shells::list(cx).to_vec() {
            let id = sh.id.clone();
            shell_chips.push(chip(sh.name.clone(), s.default_shell == sh.id, move |cx| {
                let id = id.clone();
                Settings::update(cx, |s| s.default_shell = id)
            }));
        }
        let shell_chips = self.chips(shell_chips, cx);
        let scrollback = self.segmented(
            "scrollback",
            &[("1000", "1 000"), ("5000", "5 000"), ("10000", "10 000"), ("50000", "50 000"), ("100000", "100 000")],
            &s.scrollback.to_string(),
            |s, v| s.scrollback = v.parse().unwrap_or(10_000),
            cx,
        );
        let wsl_distros: Vec<String> = shells::list(cx)
            .iter()
            .filter_map(|sh| sh.id.strip_prefix("wsl:").map(|d| d.to_string()))
            .collect();
        let wsl_integration = (!wsl_distros.is_empty()).then(|| {
            let mut btns = div().flex().flex_wrap().items_center().justify_end().gap(px(6.));
            for (idx, distro) in wsl_distros.into_iter().enumerate() {
                let label = inal_ui::i18n::fill(t!("Install for {distro}"), &[("distro", &distro)]);
                let d_name = distro.clone();
                btns = btns.child(
                    div()
                        .id(("wsl-install", idx))
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(px(7.))
                        .bg(p.tile_bg)
                        .border_1()
                        .border_color(p.divider)
                        .text_xs()
                        .text_color(p.text)
                        .cursor_pointer()
                        .hover(|st| st.bg(p.hover).border_color(p.accent))
                        .child(label)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            let target = d_name.clone();
                            let task = cx.background_executor().spawn(async move {
                                inal_term::install_wsl_integration(Some(&target))
                            });
                            cx.spawn(async move |this, cx| {
                                let res = task.await;
                                let _ = this.update(cx, |this, cx| {
                                    this.wsl_status = Some(match res {
                                        Ok(msg) => (true, msg.into()),
                                        Err(err) => (false, err.into()),
                                    });
                                    cx.notify();
                                });
                            })
                            .detach();
                        })),
                );
            }
            div()
                .flex()
                .flex_col()
                .items_end()
                .gap(px(6.))
                .child(btns)
                .when_some(self.wsl_status.clone(), |d, (ok, msg)| {
                    let col = if ok { Hsla { h: 145.0 / 360.0, s: 0.55, l: 0.52, a: 1.0 } } else { p.danger };
                    d.child(div().text_xs().text_color(col).child(msg))
                })
                .into_any_element()
        });

        // ---- notifications & sounds ----
        let sound_preset_seg = self.segmented(
            "sound",
            &[
                ("off", t!("Off")),
                ("chime", t!("Chime")),
                ("ping", t!("Ping")),
                ("bell", t!("Bell")),
                ("system", t!("System")),
            ],
            &s.notification_sound,
            |s, v| {
                s.notification_sound = v.into();
                sound::play(v, sound::Cue::Done);
            },
            cx,
        );
        let test_preset = s.notification_sound.clone();
        let sound_enabled = s.notification_sound != "off";
        let sound_control = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(sound_preset_seg)
            .when(sound_enabled, |d| {
                d.child(
                    div()
                        .id("sound-test")
                        .h(px(30.))
                        .px(px(10.))
                        .rounded(px(7.))
                        .bg(p.tile_bg)
                        .border_1()
                        .border_color(p.divider)
                        .flex()
                        .items_center()
                        .text_xs()
                        .text_color(p.text_secondary)
                        .cursor_pointer()
                        .hover(|st| st.bg(p.hover).text_color(p.text))
                        .child(t!("Test"))
                        .on_click(move |_, _, _| sound::play(&test_preset, sound::Cue::Done)),
                )
            })
            .into_any_element();
        let sound_done = self.switch("sound-done", s.sound_on_done, |s| s.sound_on_done = !s.sound_on_done, cx);
        let sound_waiting = self.switch("sound-waiting", s.sound_on_waiting, |s| s.sound_on_waiting = !s.sound_on_waiting, cx);
        let sound_notify = self.switch("sound-notify", s.sound_on_notify, |s| s.sound_on_notify = !s.sound_on_notify, cx);
        let sound_bg = self.switch("sound-bg", s.sound_only_background, |s| s.sound_only_background = !s.sound_only_background, cx);

        // ---- shortcuts ----
        let shortcut_rows = self.shortcuts_rows(&s, &p, cx);

        // ---- file tree, language ----
        let follow = self.switch("follow", s.follow_cwd, |s| s.follow_cwd = !s.follow_cwd, cx);
        let tree_at_start = self.switch("tree-at-start", s.show_file_tree, |s| s.show_file_tree = !s.show_file_tree, cx);
        let hidden = self.switch("hidden", s.show_hidden, |s| s.show_hidden = !s.show_hidden, cx);
        let language = self.segmented(
            "language",
            &[("inherit", t!("Automatic")), ("en", "English"), ("tr", "Türkçe")],
            &s.language,
            |s, v| {
                s.language = v.into();
                // "inherit" falls back to rustyfiles' --lang, then Windows'
                inal_ui::i18n::init(Some(v), crate::LANG_ARG.get().and_then(|a| a.as_deref()));
            },
            cx,
        );

        let r = |this: &Self, label: &'static str, hint: Option<&'static str>, control: AnyElement| this.row(label, hint, control, stack, &p);
        let look_rows = vec![
            r(self, t!("Colour mode"), Some(t!("Light, dark or pure black over any backdrop")), mode),
            r(self, t!("Backdrop"), Some(t!("What shows through the window. HyperGlass is live desktop glass")), backdrop),
            r(self, t!("Tint"), Some(t!("How much colour lies over the backdrop")), tint),
            r(self, t!("Terminal opacity"), Some(t!("How much the terminal covers the backdrop")), opacity),
            r(self, t!("Accent"), Some(t!("Cursor, selection and highlights, over any theme")), accent),
            r(self, t!("Icon theme"), Some(t!("File tree icons")), icon_chips),
            r(self, t!("Animations"), None, animations),
        ];
        let mut terminal_rows = vec![
            r(self, t!("Font"), None, font_chips),
            r(self, t!("Font size"), Some(t!("Ctrl+= and Ctrl+- change one terminal")), font_size),
            r(self, t!("Line height"), None, line_height),
            r(self, t!("Cursor"), None, cursor),
            r(self, t!("Blinking cursor"), None, blink),
            r(self, t!("Copy on select"), None, copy_on_select),
            r(self, t!("Right-click menu"), Some(t!("Off copies selection or pastes directly")), right_click_menu),
            r(self, t!("Confirm closing busy tab"), Some(t!("Ask before closing a tab with a running process")), confirm_close),
            r(self, t!("Confirm multi-line paste"), Some(t!("Ask before pasting text with multiple lines")), confirm_paste),
            r(self, t!("Default shell"), Some(t!("What a new tab starts")), shell_chips),
            r(self, t!("Scrollback"), Some(t!("Lines each terminal keeps")), scrollback),
        ];
        if let Some(wsl_ctrl) = wsl_integration {
            terminal_rows.push(r(
                self,
                t!("WSL shell integration"),
                Some(t!("Adds OSC 7 folder tracking & OSC 133 prompt marks to zsh/bash")),
                wsl_ctrl,
            ));
        }
        let notification_rows = vec![
            r(self, t!("Notification sound"), Some(t!("Played for agent events and terminal bells")), sound_control),
            r(self, t!("When agent finishes"), Some(t!("OSC 7501 done or error status")), sound_done),
            r(self, t!("When agent asks for input"), Some(t!("OSC 7501 waiting/blocked status")), sound_waiting),
            r(self, t!("On bell or notification"), Some(t!("Terminal bell, OSC 9, 777 and 99")), sound_notify),
            r(self, t!("Only in background"), Some(t!("Skip sound while looking at the tab")), sound_bg),
        ];
        let tree_rows = vec![
            r(self, t!("Open at start"), Some(t!("Otherwise the logo or Ctrl+Shift+B opens it")), tree_at_start),
            r(self, t!("Follow the terminal's folder"), None, follow),
            r(self, t!("Show hidden files"), Some(t!("Dimmed when shown")), hidden),
        ];
        let language_rows = vec![r(self, t!("Language"), None, language)];

        let titles = [t!("Look"), t!("Terminal"), t!("Notifications"), t!("Shortcuts"), t!("File tree"), t!("Language")];
        let section_bounds = self.section_bounds.clone();
        let section = |ix: usize, top: Vec<AnyElement>, rows: Vec<AnyElement>| {
            let slot = section_bounds[ix].clone();
            div()
                .id(("section", ix))
                .relative()
                .w_full()
                .flex()
                .justify_center()
                .px(px(if stack { 20. } else { 40. }))
                .pt(px(if ix == 0 { 34. } else { 56. }))
                .child(canvas(move |b, _, _| slot.set(Some(b)), |_, _, _, _| {}).absolute().inset_0())
                .child(
                    div()
                        .w_full()
                        .max_w(px(CONTENT_W))
                        .flex()
                        .flex_col()
                        .child(div().pb(px(18.)).text_size(px(24.)).line_height(px(30.)).font_weight(FontWeight::SEMIBOLD).child(titles[ix]))
                        .children(top.into_iter().map(|e| div().pb(px(28.)).child(e)))
                        .child(div().flex().flex_col().border_b_1().border_color(p.divider).children(rows)),
                )
        };
        let sections = vec![
            section(0, vec![specimen, themes], look_rows),
            section(1, vec![], terminal_rows),
            section(2, vec![], notification_rows),
            section(3, vec![], shortcut_rows),
            section(4, vec![], tree_rows),
            section(5, vec![], language_rows),
        ];

        // ---- the nav rail ----
        let active = self.current_section(sections.len());
        let marker = self.motion("nav", active as f32 * 32., animate);
        let nav = show_nav.then(|| {
            let mut items = div().relative().flex().flex_col().child(div().absolute().left_0().top(px(marker + 8.)).w(px(2.)).h(px(16.)).rounded_full().bg(p.accent));
            for (i, title) in titles.iter().enumerate() {
                let on = i == active;
                items = items.child(
                    div()
                        .id(("nav", i))
                        .h(px(32.))
                        .pl(px(14.))
                        .flex()
                        .items_center()
                        .text_sm()
                        .cursor_pointer()
                        .text_color(if on { p.text } else { p.text_secondary })
                        .when(on, |d| d.font_weight(FontWeight::MEDIUM))
                        .hover(|s| s.text_color(p.text))
                        .child(*title)
                        .on_click(cx.listener(move |this, _, _, cx| this.go_to(i, cx))),
                );
            }
            let link = |id: &'static str, label: &'static str, path: std::path::PathBuf, folder: bool| {
                div().id(id).text_xs().text_color(p.text_tertiary).cursor_pointer().hover(|s| s.text_color(p.accent)).child(label).on_click(move |_, _, cx| {
                    if folder {
                        let _ = std::fs::create_dir_all(&path);
                    }
                    cx.open_with_system(&path)
                })
            };
            div()
                .w(px(NAV_W))
                .flex_none()
                .h_full()
                .flex()
                .flex_col()
                .pt(px(34.))
                .pb(px(18.))
                .px(px(20.))
                .border_r_1()
                .border_color(p.divider)
                .child(div().pl(px(14.)).pb(px(18.)).text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child(t!("Settings")))
                .child(items)
                .child(div().flex_1())
                .child(
                    div()
                        .pl(px(14.))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(link("open-settings-file", t!("Open settings.toml"), inal_ui::paths::settings_file(), false))
                        .child(link("open-themes-folder", t!("Open the themes folder"), inal_ui::paths::themes_dir(), true)),
                )
        });

        if self.any_running() || (animate && now - self.opened < 1.0) {
            window.request_animation_frame();
        }

        let width_slot = self.width.clone();
        div()
            .id("settings-page")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .relative()
            .size_full()
            .flex()
            .bg(p.content_bg)
            .text_color(p.text)
            .child(
                canvas(
                    move |b, window, _| {
                        // a new width redraws at once, so the layout that depends on it follows the resize
                        let w = f32::from(b.size.width);
                        if (width_slot.get() - w).abs() > 0.5 {
                            width_slot.set(w);
                            window.refresh();
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                if let Some(d) = this.dragging {
                    if e.pressed_button == Some(MouseButton::Left) {
                        this.drag_to(d, e.position.x, cx);
                    } else {
                        this.dragging = None;
                    }
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, _| this.dragging = None))
            .when_some(nav, |d, nav| d.child(nav))
            .child(
                div()
                    .id("settings-scroll")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .on_scroll(cx.listener(|this, _, _, cx| {
                        this.gliding = None;
                        cx.notify();
                    }))
                    .children(sections)
                    .child(div().h(px(64.))),
            )
    }
}

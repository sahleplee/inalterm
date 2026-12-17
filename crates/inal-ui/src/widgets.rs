//! Small shared pieces drawn in the house look: an icon button, a tooltip, dividers and key hints. They read the
//! `Theme` global, so they follow rustyfiles' palette and a Zed theme.

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::icons::{IconName, icon};
use crate::theme::Theme;

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// A square, borderless button with one icon. The fill shows on hover and press; `active` keeps an accent-tinted fill.
#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: IconName,
    size: Pixels,
    tooltip: Option<SharedString>,
    keys: Option<SharedString>,
    active: bool,
    disabled: bool,
    on_click: Option<ClickHandler>,
}

pub fn icon_button(id: impl Into<ElementId>, icon: IconName) -> IconButton {
    IconButton {
        id: id.into(),
        icon,
        size: px(28.),
        tooltip: None,
        keys: None,
        active: false,
        disabled: false,
        on_click: None,
    }
}

impl IconButton {
    /// The button's side (the icon is a bit over half of it).
    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }

    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    /// A key hint shown in the tooltip, as gpui writes keystrokes ("ctrl-shift-t").
    pub fn keys(mut self, keys: impl Into<SharedString>) -> Self {
        self.keys = Some(keys.into());
        self
    }

    /// Optional key hint shown in the tooltip (`None` hides the hint).
    pub fn maybe_keys(mut self, keys: Option<impl Into<SharedString>>) -> Self {
        self.keys = keys.map(Into::into);
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn on_click(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Rc::new(f));
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = *Theme::get(cx).palette();
        let fg = if self.disabled {
            p.text_tertiary
        } else if self.active {
            p.accent
        } else {
            p.text_secondary
        };
        let glyph = (f32::from(self.size) * 0.55).round();
        let mut el = div()
            .id(self.id)
            // a hitbox of its own, so a title bar's drag area does not take the click
            .occlude()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(self.size)
            .rounded(px(6.))
            .when(self.active, |d| d.bg(Hsla { a: 0.14, ..p.accent }))
            .child(icon(self.icon, px(glyph), fg));
        if !self.disabled {
            el = el
                .cursor_pointer()
                .hover(move |s| s.bg(p.hover).text_color(p.text))
                .active(move |s| s.bg(p.pressed));
            if let Some(f) = self.on_click {
                el = el.on_click(move |e, w, cx| f(e, w, cx));
            }
        }
        if let Some(text) = self.tooltip {
            let keys = self.keys;
            el = el.tooltip(move |window, cx| tooltip(text.clone(), keys.clone(), window, cx));
        }
        el
    }
}

/// The tooltip view.
pub struct TooltipView {
    text: SharedString,
    keys: Option<SharedString>,
}

impl Render for TooltipView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Theme::get(cx).palette();
        // a tooltip floats over anything: opaque, whatever the palette's see-through surfaces
        let bg = Hsla { a: 1.0, ..p.card_bg };
        div().pt(px(6.)).child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(6.))
                .bg(bg)
                .border_1()
                .border_color(p.border)
                .shadow_md()
                .text_xs()
                .text_color(p.text)
                .child(self.text.clone())
                .when_some(self.keys.clone(), |d, k: SharedString| d.child(kbd_hint(k.as_ref()))),
        )
    }
}

/// Builds a tooltip view (for `.tooltip(move |w, cx| tooltip(...))`).
pub fn tooltip(text: SharedString, keys: Option<SharedString>, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|_| TooltipView { text, keys }).into()
}

/// A 1 px horizontal line in the divider colour.
pub fn divider_h(cx: &App) -> Div {
    div().h(px(1.)).w_full().flex_none().bg(Theme::get(cx).palette().divider)
}

/// A 1 px vertical line in the divider colour.
pub fn divider_v(cx: &App) -> Div {
    div().w(px(1.)).h_full().flex_none().bg(Theme::get(cx).palette().divider)
}

/// Key caps for a keystroke as gpui writes it ("ctrl-shift-t", "ctrl-k ctrl-s"), drawn in the text colour the parent
/// sets. Modifiers are spelled the Windows way.
pub fn kbd_hint(keys: &str) -> Div {
    let mut row = div().flex().items_center().gap(px(2.)).text_xs().opacity(0.75);
    for (i, chord) in keys.split_whitespace().enumerate() {
        if i > 0 {
            row = row.child(div().px(px(2.)).child(" "));
        }
        // "ctrl--" is ctrl and minus: the key after the last separator may itself be '-'
        let (mods, key) = match chord.strip_suffix("--") {
            Some(m) => (m, "-"),
            None if chord == "-" => ("", "-"),
            None => chord.rsplit_once('-').unwrap_or(("", chord)),
        };
        for part in mods.split('-').filter(|p| !p.is_empty()).chain(std::iter::once(key)) {
            row = row.child(div().px(px(4.)).rounded(px(3.)).border_1().border_color(gpui_kit::hsla(0., 0., 0.5, 0.35)).child(key_label(part)));
        }
    }
    row
}

fn key_label(part: &str) -> SharedString {
    match part {
        "ctrl" => "Ctrl".into(),
        "shift" => "Shift".into(),
        "alt" => "Alt".into(),
        "cmd" | "super" | "win" | "platform" => "Win".into(),
        "enter" => "Enter".into(),
        "escape" => "Esc".into(),
        "backspace" => "⌫".into(),
        "tab" => "Tab".into(),
        "space" => "Space".into(),
        "up" => "↑".into(),
        "down" => "↓".into(),
        "left" => "←".into(),
        "right" => "→".into(),
        other if other.chars().count() == 1 => other.to_uppercase().into(),
        other => {
            let mut c = other.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default().into()
        }
    }
}

#[cfg(test)]
mod tests {
    // (not `super::*`: gpui's own `test` macro would shadow the built-in one)
    use super::key_label;

    #[test]
    fn key_labels() {
        assert_eq!(key_label("ctrl").as_ref(), "Ctrl");
        assert_eq!(key_label("t").as_ref(), "T");
        assert_eq!(key_label("f5").as_ref(), "F5");
        assert_eq!(key_label("pageup").as_ref(), "Pageup");
    }
}

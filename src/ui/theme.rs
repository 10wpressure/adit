//! The semantic palette.
//!
//! Widgets ask for meaning — a focused border, a production badge, a
//! writable connection — never for a colour. That indirection is nearly free
//! to add now and painful later, which is why it exists before there is a
//! single theme to choose between.
//!
//! The default is terminal ANSI, so adit inherits whatever the user's
//! terminal already looks right in, with no configuration. Concrete themes
//! come later: the plan is to map base16/base24 palettes onto this struct
//! rather than hand-port Catppuccin and Tokyo Night one at a time.

use crate::db::Access;
use edtui::EditorTheme;
use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub fg: Color,
    pub bg: Color,
    /// secondary text: type names, hints, collapsed rows
    pub muted: Color,
    /// the focused pane, and anything asking to be looked at
    pub accent: Color,
    /// where an unfocused pane's cursor is resting
    pub resting: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
    /// text drawn on top of `danger`
    pub on_danger: Color,
    pub keyword: Color,
    pub string: Color,
    pub number: Color,
    pub comment: Color,
}

impl Default for Palette {
    /// ANSI, so the terminal's own scheme decides the actual hues.
    fn default() -> Self {
        Self {
            fg: Color::Reset,
            bg: Color::Reset,
            muted: Color::DarkGray,
            accent: Color::Cyan,
            resting: Color::DarkGray,
            success: Color::Green,
            warning: Color::Yellow,
            danger: Color::Red,
            on_danger: Color::White,
            keyword: Color::Magenta,
            string: Color::Green,
            number: Color::Yellow,
            comment: Color::DarkGray,
        }
    }
}

impl Palette {
    pub fn border(self, focused: bool) -> Style {
        Style::default().fg(if focused { self.accent } else { self.muted })
    }

    /// Each pane keeps its own cursor, so an unfocused one stays visible but
    /// quieter — otherwise the row you chose and the row your cursor happens
    /// to be on look identical.
    pub fn selection(self, focused: bool) -> Style {
        if focused {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().bg(self.resting)
        }
    }

    /// Read-only is the state worth trusting, so it is drawn calmly; a
    /// connection that can write says so in a colour that stops the eye.
    pub fn access(self, access: Access) -> Style {
        Style::default().fg(match access {
            Access::ReadOnly => self.accent,
            Access::ReadWrite => self.danger,
        })
    }

    pub fn activity(self, busy: bool) -> Style {
        Style::default().fg(if busy { self.warning } else { self.success })
    }

    /// Unmissable on purpose.
    pub fn production_badge(self) -> Style {
        Style::default()
            .bg(self.danger)
            .fg(self.on_danger)
            .add_modifier(Modifier::BOLD)
    }

    pub fn production_mark(self) -> Style {
        Style::default()
            .fg(self.danger)
            .add_modifier(Modifier::BOLD)
    }

    /// A question that should not be answered by reflex.
    pub fn alert(self) -> Style {
        Style::default().fg(self.danger)
    }

    /// The characters a filter matched. Bold and accented rather than a
    /// background, so it reads on the selected row too.
    pub fn match_hit(self) -> Style {
        Style::default()
            .fg(self.accent)
            .add_modifier(Modifier::BOLD)
    }

    pub fn keyword_style(self) -> Style {
        Style::default().fg(self.keyword)
    }

    pub fn string_style(self) -> Style {
        Style::default().fg(self.string)
    }

    pub fn number_style(self) -> Style {
        Style::default().fg(self.number)
    }

    pub fn comment_style(self) -> Style {
        Style::default()
            .fg(self.comment)
            .add_modifier(Modifier::ITALIC)
    }

    /// edtui ships a theme of its own, and its default hardcodes
    /// `Color::Rgb` — a black background, a white cursor, a yellow
    /// selection. Left alone it paints a black rectangle inside the query
    /// pane that ignores the terminal scheme, so the editor becomes the one
    /// widget a theme cannot reach. Handing it the palette closes that hole.
    ///
    /// The status line is dropped: the pane border already says
    /// `query · NORMAL`, and edtui's own version repeats it in colours of
    /// its choosing.
    pub fn editor_theme(self) -> EditorTheme<'static> {
        EditorTheme::default()
            .base(Style::default().fg(self.fg).bg(self.bg))
            // reversed rather than a fixed pair, so the cursor stays legible
            // over a highlighted keyword and in a light terminal
            .cursor_style(self.selection(true))
            .selection_style(self.selection(false))
            .line_numbers_style(Style::default().fg(self.muted))
            .hide_status_line()
    }

    pub fn hint(self) -> Style {
        Style::default().add_modifier(Modifier::DIM)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule the palette exists to enforce. A raw colour in widget code
    /// is a corner no theme can reach, and they arrive one at a time.
    #[test]
    fn no_widget_code_names_a_colour() {
        for (name, src) in [
            ("draw.rs", include_str!("draw.rs")),
            ("catalog.rs", include_str!("catalog.rs")),
            ("workspace.rs", include_str!("workspace.rs")),
            ("complete.rs", include_str!("complete.rs")),
            ("keys.rs", include_str!("keys.rs")),
        ] {
            assert!(
                !src.contains("Color::"),
                "{name} names a colour directly; add a role to Palette instead"
            );
        }
    }

    #[test]
    fn focus_and_access_are_visibly_different_states() {
        let p = Palette::default();
        assert_ne!(p.border(true), p.border(false));
        assert_ne!(p.selection(true), p.selection(false));
        assert_ne!(p.access(Access::ReadOnly), p.access(Access::ReadWrite));
        assert_ne!(p.activity(true), p.activity(false));
    }

    /// edtui's default theme is the one place a fixed colour can still
    /// reach the screen, so the palette must actually displace it.
    #[test]
    fn the_editor_theme_comes_from_the_palette() {
        let p = Palette::default();
        let t = p.editor_theme();
        assert_eq!(t.base_style(), Style::default().fg(p.fg).bg(p.bg));
        assert_eq!(t.cursor_style, p.selection(true));
        assert_eq!(t.selection_style, p.selection(false));
        // the border already carries the mode
        assert!(t.status_line.is_none());
        // and nothing survives from edtui's Rgb defaults
        for style in [t.base_style(), t.cursor_style, t.selection_style] {
            for colour in [style.fg, style.bg] {
                assert!(
                    !matches!(colour, Some(Color::Rgb(..))),
                    "a fixed colour reached the editor: {colour:?}"
                );
            }
        }
    }

    /// Text and background default to the terminal's own, so adit looks
    /// right in a light scheme without being told about it.
    #[test]
    fn the_default_defers_to_the_terminal() {
        let p = Palette::default();
        assert_eq!(p.fg, Color::Reset);
        assert_eq!(p.bg, Color::Reset);
    }
}

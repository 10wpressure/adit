//! The semantic palette.
//!
//! Widgets ask for meaning — a focused border, a production badge, a
//! writable connection — never for a colour. That indirection is nearly free
//! to add now and painful later, which is why it exists before there is a
//! single theme to choose between.
//!
//! The default is terminal ANSI, so adit inherits whatever the user's
//! terminal already looks right in, with no configuration. That is not a
//! placeholder: someone who has spent an evening on their terminal colours
//! should keep them, and a tool that paints fixed RGB over a careful
//! scheme is a tool they fight. edtui's own theme and syntect were both
//! turned down for exactly that.
//!
//! So a named theme is **opt-in**, and nothing here changes unless the
//! config asks by name. A theme that fails to load is a warning and the
//! default, never a refusal to start — the same rule `[keys]` follows.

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

/// A hex literal as a terminal colour. `const`, so the built-ins below
/// are compile-time tables rather than functions that run at startup.
const fn rgb(v: u32) -> Color {
    // the truncation is the point: each `as u8` keeps one byte of the hex
    #[allow(clippy::cast_possible_truncation)]
    Color::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// The themes adit ships, by the name people call them.
///
/// Four, not a gallery: each is thirteen colours and every one of them is
/// a thing to keep right. Anything else belongs in `[theme.colors]`, which
/// can express all of them.
pub const BUILT_IN: &[&str] = &[
    "catppuccin-mocha",
    "catppuccin-latte",
    "tokyo-night",
    "gruvbox-dark",
    "nord",
];

// `unreadable_literal` wants `0x00cd_d6f4`. A six-digit hex colour is the
// one spelling every palette on the internet is published in, and breaking
// it up makes these impossible to check against the source they came from.
#[allow(clippy::unreadable_literal)]
fn built_in(name: &str) -> Option<Palette> {
    Some(match name {
        "catppuccin-mocha" => Palette {
            fg: rgb(0xcdd6f4),
            bg: rgb(0x1e1e2e),
            muted: rgb(0x6c7086),
            accent: rgb(0x89b4fa),
            resting: rgb(0x585b70),
            success: rgb(0xa6e3a1),
            warning: rgb(0xf9e2af),
            danger: rgb(0xf38ba8),
            on_danger: rgb(0x1e1e2e),
            keyword: rgb(0xcba6f7),
            string: rgb(0xa6e3a1),
            number: rgb(0xfab387),
            comment: rgb(0x6c7086),
        },
        "catppuccin-latte" => Palette {
            fg: rgb(0x4c4f69),
            bg: rgb(0xeff1f5),
            muted: rgb(0x9ca0b0),
            accent: rgb(0x1e66f5),
            resting: rgb(0xacb0be),
            success: rgb(0x40a02b),
            warning: rgb(0xdf8e1d),
            danger: rgb(0xd20f39),
            on_danger: rgb(0xeff1f5),
            keyword: rgb(0x8839ef),
            string: rgb(0x40a02b),
            number: rgb(0xfe640b),
            comment: rgb(0x9ca0b0),
        },
        "tokyo-night" => Palette {
            fg: rgb(0xc0caf5),
            bg: rgb(0x1a1b26),
            muted: rgb(0x565f89),
            accent: rgb(0x7aa2f7),
            resting: rgb(0x545c7e),
            success: rgb(0x9ece6a),
            warning: rgb(0xe0af68),
            danger: rgb(0xf7768e),
            on_danger: rgb(0x1a1b26),
            keyword: rgb(0xbb9af7),
            string: rgb(0x9ece6a),
            number: rgb(0xff9e64),
            comment: rgb(0x565f89),
        },
        "gruvbox-dark" => Palette {
            fg: rgb(0xebdbb2),
            bg: rgb(0x282828),
            muted: rgb(0x928374),
            accent: rgb(0x83a598),
            resting: rgb(0x665c54),
            success: rgb(0xb8bb26),
            warning: rgb(0xfabd2f),
            danger: rgb(0xfb4934),
            on_danger: rgb(0x282828),
            keyword: rgb(0xd3869b),
            string: rgb(0xb8bb26),
            number: rgb(0xfe8019),
            comment: rgb(0x928374),
        },
        "nord" => Palette {
            fg: rgb(0xd8dee9),
            bg: rgb(0x2e3440),
            muted: rgb(0x4c566a),
            accent: rgb(0x88c0d0),
            resting: rgb(0x434c5e),
            success: rgb(0xa3be8c),
            warning: rgb(0xebcb8b),
            danger: rgb(0xbf616a),
            on_danger: rgb(0x2e3440),
            keyword: rgb(0xb48ead),
            string: rgb(0xa3be8c),
            number: rgb(0xd08770),
            comment: rgb(0x4c566a),
        },
        _ => return None,
    })
}

/// `#rrggbb`, or a terminal colour name.
///
/// Both, because the default palette is expressed in terminal names and a
/// user overriding one role should be able to stay in that world rather
/// than being forced to pick a hex that fights the other twelve.
fn parse_colour(text: &str) -> Option<Color> {
    let t = text.trim();
    if let Some(hex) = t.strip_prefix('#') {
        if hex.len() != 6 {
            return None;
        }
        return u32::from_str_radix(hex, 16).ok().map(rgb);
    }
    Some(
        match t.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
            "reset" | "default" => Color::Reset,
            "black" => Color::Black,
            "red" => Color::Red,
            "green" => Color::Green,
            "yellow" => Color::Yellow,
            "blue" => Color::Blue,
            "magenta" => Color::Magenta,
            "cyan" => Color::Cyan,
            "gray" | "grey" | "white" => Color::Gray,
            "darkgray" | "darkgrey" => Color::DarkGray,
            "lightred" => Color::LightRed,
            "lightgreen" => Color::LightGreen,
            "lightyellow" => Color::LightYellow,
            "lightblue" => Color::LightBlue,
            "lightmagenta" => Color::LightMagenta,
            "lightcyan" => Color::LightCyan,
            "brightwhite" => Color::White,
            _ => return None,
        },
    )
}

impl Palette {
    /// The palette the config asks for, and whatever could not be
    /// honoured.
    ///
    /// Warnings rather than errors throughout: a misspelled colour must
    /// not stand between someone and their database, and `[keys]` already
    /// set that precedent.
    pub fn from_config(theme: &crate::config::Theme) -> (Self, Vec<String>) {
        let mut notes = Vec::new();
        let mut palette = match theme.name.as_deref() {
            None => Self::default(),
            Some(name) => built_in(name).unwrap_or_else(|| {
                notes.push(format!(
                    "no theme called {name:?}; using the terminal's own colours. \
                     Built in: {}",
                    BUILT_IN.join(", ")
                ));
                Self::default()
            }),
        };

        for (role, value) in &theme.colors {
            let Some(colour) = parse_colour(value) else {
                notes.push(format!(
                    "{role} = {value:?} is not a colour; use #rrggbb or a \
                     terminal name like `cyan`"
                ));
                continue;
            };
            if !palette.set(role, colour) {
                notes.push(format!(
                    "there is no colour called {role:?}; adit has: {}",
                    Self::ROLES.join(", ")
                ));
            }
        }
        (palette, notes)
    }

    /// The names `[theme.colors]` accepts, which are the fields below.
    pub const ROLES: [&'static str; 13] = [
        "fg",
        "bg",
        "muted",
        "accent",
        "resting",
        "success",
        "warning",
        "danger",
        "on_danger",
        "keyword",
        "string",
        "number",
        "comment",
    ];

    /// One role by name. False when there is no such role — the caller
    /// turns that into a warning rather than guessing which was meant.
    fn set(&mut self, role: &str, colour: Color) -> bool {
        let slot = match role {
            "fg" => &mut self.fg,
            "bg" => &mut self.bg,
            "muted" => &mut self.muted,
            "accent" => &mut self.accent,
            "resting" => &mut self.resting,
            "success" => &mut self.success,
            "warning" => &mut self.warning,
            "danger" => &mut self.danger,
            "on_danger" => &mut self.on_danger,
            "keyword" => &mut self.keyword,
            "string" => &mut self.string,
            "number" => &mut self.number,
            "comment" => &mut self.comment,
            _ => return false,
        };
        *slot = colour;
        true
    }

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

#[cfg(test)]
mod theme_config_tests {
    use super::*;
    use crate::config::Theme;

    fn theme(toml: &str) -> Theme {
        toml::from_str(toml).expect("valid toml")
    }

    /// The criterion the whole feature turns on. Someone who has spent an
    /// evening on their terminal colours keeps them, and nothing adit
    /// ships changes that unless they ask by name.
    #[test]
    fn no_theme_section_leaves_the_palette_exactly_as_it_was() {
        let (p, notes) = Palette::from_config(&Theme::default());
        assert_eq!(p, Palette::default(), "an absent [theme] changed a colour");
        assert_eq!(notes, Vec::<String>::new());

        // and an empty one, which is a different thing in TOML
        let (p, notes) = Palette::from_config(&theme(""));
        assert_eq!(p, Palette::default());
        assert_eq!(notes, Vec::<String>::new());
    }

    #[test]
    fn a_named_theme_replaces_every_role() {
        let (p, notes) = Palette::from_config(&theme("name = \"tokyo-night\""));
        assert!(notes.is_empty(), "{notes:?}");
        assert_ne!(p, Palette::default());
        // every role, not a handful: a theme that left four on ANSI would
        // look wrong in exactly the places nobody screenshots
        for c in [
            p.fg,
            p.bg,
            p.muted,
            p.accent,
            p.resting,
            p.success,
            p.warning,
            p.danger,
            p.on_danger,
            p.keyword,
            p.string,
            p.number,
            p.comment,
        ] {
            assert!(
                matches!(c, Color::Rgb(..)),
                "{c:?} is still a terminal colour"
            );
        }
    }

    /// Every name advertised has to resolve, or the list is a lie.
    #[test]
    fn every_built_in_name_loads_and_they_differ() {
        let mut seen = Vec::new();
        for name in BUILT_IN {
            let (p, notes) = Palette::from_config(&theme(&format!("name = {name:?}")));
            assert!(notes.is_empty(), "{name}: {notes:?}");
            assert!(!seen.contains(&p), "{name} is a duplicate of another theme");
            seen.push(p);
        }
        assert_eq!(seen.len(), BUILT_IN.len());
    }

    /// A misspelled theme must not stand between someone and a database.
    #[test]
    fn an_unknown_name_warns_and_falls_back() {
        let (p, notes) = Palette::from_config(&theme("name = \"draculaa\""));
        assert_eq!(p, Palette::default());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("draculaa"), "{notes:?}");
        // and it says what there is, rather than leaving a guess
        assert!(notes[0].contains("tokyo-night"), "{notes:?}");
    }

    #[test]
    fn an_override_changes_one_role_and_leaves_the_rest() {
        let (p, notes) = Palette::from_config(&theme("[colors]\naccent = \"#ff00aa\"\n"));
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(p.accent, Color::Rgb(0xff, 0x00, 0xaa));
        let d = Palette::default();
        assert_eq!(p.muted, d.muted);
        assert_eq!(p.keyword, d.keyword);
    }

    /// Overrides apply on top of a name, not instead of it.
    #[test]
    fn an_override_wins_over_the_named_theme() {
        let (p, _) = Palette::from_config(&theme("name = \"nord\"\n[colors]\ndanger = \"red\"\n"));
        assert_eq!(p.danger, Color::Red, "the override lost to the theme");
        assert_eq!(
            p.accent,
            Color::Rgb(0x88, 0xc0, 0xd0),
            "the rest of nord should still be there"
        );
    }

    /// A terminal name as well as a hex, so overriding one role does not
    /// force someone out of the world the other twelve live in.
    #[test]
    fn both_spellings_of_a_colour_are_understood() {
        assert_eq!(parse_colour("#0a0b0c"), Some(Color::Rgb(10, 11, 12)));
        assert_eq!(parse_colour("  cyan "), Some(Color::Cyan));
        assert_eq!(parse_colour("dark-gray"), Some(Color::DarkGray));
        assert_eq!(parse_colour("DarkGrey"), Some(Color::DarkGray));
        assert_eq!(parse_colour("reset"), Some(Color::Reset));

        assert_eq!(parse_colour("#fff"), None, "three digits is not accepted");
        assert_eq!(parse_colour("#gggggg"), None);
        assert_eq!(parse_colour("puce"), None);
    }

    #[test]
    fn a_bad_colour_and_a_bad_role_each_warn_and_are_skipped() {
        let (p, notes) = Palette::from_config(&theme(
            "[colors]\naccent = \"puce\"\nbackgrnd = \"#000000\"\n",
        ));
        assert_eq!(p, Palette::default(), "something was applied anyway");
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("puce")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("backgrnd")), "{notes:?}");
        // and the role warning lists what there is
        assert!(notes.iter().any(|n| n.contains("on_danger")), "{notes:?}");
    }

    /// The claim the documentation makes: thirteen colours and no `name`
    /// is a complete theme, so a palette adit has never heard of needs no
    /// pull request. Without this, `[theme.colors]` is only a patch on
    /// somebody else's taste.
    #[test]
    fn colours_alone_are_a_whole_theme() {
        let body: String = std::iter::once("[colors]".to_string())
            .chain(
                Palette::ROLES
                    .iter()
                    .enumerate()
                    .map(|(i, role)| format!("{role} = \"#0000{:02x}\"", i + 1)),
            )
            .collect::<Vec<_>>()
            .join("\n");

        let (p, notes) = Palette::from_config(&theme(&body));
        assert_eq!(notes, Vec::<String>::new(), "a role was not understood");
        for (i, c) in [
            p.fg,
            p.bg,
            p.muted,
            p.accent,
            p.resting,
            p.success,
            p.warning,
            p.danger,
            p.on_danger,
            p.keyword,
            p.string,
            p.number,
            p.comment,
        ]
        .into_iter()
        .enumerate()
        {
            // each role got its own distinct colour, so none was dropped
            // and none was written into a neighbour
            assert_eq!(
                c,
                Color::Rgb(0, 0, u8::try_from(i + 1).expect("thirteen")),
                "{} did not take its colour",
                Palette::ROLES[i]
            );
        }
        assert_ne!(p, Palette::default());
    }

    /// `ROLES` is what the warning offers, so it has to be the set `set`
    /// actually accepts — a list that drifts is worse than none.
    #[test]
    fn every_advertised_role_can_be_set() {
        for role in Palette::ROLES {
            let mut p = Palette::default();
            assert!(
                p.set(role, Color::Rgb(1, 2, 3)),
                "{role} is advertised but not settable"
            );
        }
        assert!(!Palette::default().set("nope", Color::Red));
    }
}

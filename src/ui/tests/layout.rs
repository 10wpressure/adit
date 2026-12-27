//! Keys arriving from a non-Latin keyboard layout.
//!
//! All of these go through `press`, which is the event loop's own sequence.
//! A test that called `handle_key` directly would pass whether or not the
//! translation is wired in at all.

use super::*;

/// The report that started this: space then the h key, with a Cyrillic
/// layout active, did nothing at all.
#[test]
fn the_leader_map_works_from_a_cyrillic_layout() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, " р");
    assert_eq!(a.focus, Focus::Catalog, "space then р should move left");

    press(&mut a, " д");
    assert_eq!(a.focus, Focus::Editor, "space then д should move right");
}

/// A quit key has to translate too, or the application cannot be left.
#[test]
fn q_quits_from_a_cyrillic_layout() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    assert!(press(&mut a, "й"));
}

/// The half of the rule that matters more: once a translated key has put
/// the editor into Insert, the next Cyrillic key is text and must arrive
/// unharmed. Otherwise adit would be unable to type Cyrillic at all.
#[test]
fn insert_mode_is_text_again_immediately() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, "ш");
    assert_eq!(a.content.editor().mode, EditorMode::Insert, "ш should be i");

    press(&mut a, "р");
    assert_eq!(
        a.content.editor().mode,
        EditorMode::Insert,
        "р should not be h here"
    );
    assert!(
        a.sql().contains('р'),
        "р should have been typed, got {:?}",
        a.sql()
    );
}

/// Visual is a command mode, as in vim, where `langmap` covers Normal,
/// Visual and operator-pending but not Insert.
#[test]
fn visual_mode_is_commands() {
    let a = app(Focus::Editor, EditorMode::Visual);
    let t = keys::translate(&a, key('р', false));
    assert_eq!(t.key.code, KeyCode::Char('h'));
}

/// An overlay owns the keyboard even while the editor is left in Insert
/// underneath it, so the answer key still has to translate.
#[test]
fn a_confirm_takes_translated_keys_over_insert_mode() {
    let mut a = app(Focus::Editor, EditorMode::Insert);
    a.confirm = Some(Confirm {
        question: "make PRODUCTION pg-prod writable?  y / n".into(),
        action: Pending::Reopen(Access::ReadWrite),
    });
    // `т` is the n key; answering no avoids reopening a connection, and
    // proves the same translation — an untranslated `т` leaves it open
    press(&mut a, "т");
    assert!(a.confirm.is_none(), "т should have answered the question");
}

/// The catalog filter is text, so a Cyrillic table name is searchable.
#[test]
fn the_filter_keeps_what_was_typed() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::Databases(vec!["события".into(), "orders".into()])),
    );
    a.workspace.expand("ch-dev");
    press(&mut a, "/соб");
    assert_eq!(
        a.workspace.filter.as_ref().map(|f| f.query.as_str()),
        Some("соб"),
        "the filter must take the letters, not commands"
    );
    assert_eq!(a.workspace.len(), 2, "the match plus its connection");
}

/// A layout with no table used to be indistinguishable from a broken
/// application. Option-h on a US Mac lands here too, which is why the
/// message asks rather than asserts.
#[test]
fn an_unreadable_key_says_so() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    press(&mut a, "λ");
    assert!(
        a.status.contains("keyboard layout?"),
        "expected a hint, got {:?}",
        a.status
    );
    // and nothing happened besides
    assert_eq!(a.focus, Focus::Editor);
}

/// A US layout must be untouched: `.` is a real key on the Windows
/// Cyrillic layout, and translating it would open the filter for everyone.
#[test]
fn an_ascii_key_is_never_rewritten() {
    let a = app(Focus::Results, EditorMode::Normal);
    for c in ['.', '/', 'h', 'q', '0'] {
        let t = keys::translate(&a, key(c, false));
        assert_eq!(t.key.code, KeyCode::Char(c));
        assert!(t.note.is_none());
    }
}

/// Pane movement lives under the leader, all of it. Bare `⇥` used to
/// cycle panes as well, which stopped being tenable once it accepts a
/// completion — one key cannot mean "next pane" and "take this
/// suggestion" in the same breath.
#[test]
fn space_tab_cycles_panes() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
    let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);

    press_keys(&mut a, &[space, tab]);
    assert_eq!(a.focus, Focus::Editor);
    press_keys(&mut a, &[space, tab]);
    assert_eq!(a.focus, Focus::Results);
    press_keys(&mut a, &[space, tab]);
    assert_eq!(a.focus, Focus::Catalog, "it should wrap");
}

#[test]
fn bare_tab_no_longer_moves_between_panes() {
    for focus in [Focus::Catalog, Focus::Results] {
        let mut a = app(focus, EditorMode::Normal);
        press_keys(&mut a, &[KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)]);
        assert_eq!(a.focus, focus, "bare tab moved from {focus:?}");
    }
}

/// And in the editor with no menu open it must not jump away either —
/// that was the behaviour that made Tab feel like it meant two things.
#[test]
fn tab_in_the_editor_stays_in_the_editor() {
    let mut a = app(Focus::Editor, EditorMode::Insert);
    assert!(a.menu.is_none());
    press_keys(&mut a, &[KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)]);
    assert_eq!(a.focus, Focus::Editor);
}

/// The arrows mean what hjkl mean. Nothing is gained by insisting on
/// the vim spelling for a direction.
#[test]
fn the_leader_takes_arrows_as_well_as_hjkl() {
    let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
    for (arrow, letter) in [
        (KeyCode::Right, 'l'),
        (KeyCode::Down, 'j'),
        (KeyCode::Left, 'h'),
        (KeyCode::Up, 'k'),
    ] {
        let mut by_arrow = app(Focus::Catalog, EditorMode::Normal);
        press_keys(
            &mut by_arrow,
            &[space, KeyEvent::new(arrow, KeyModifiers::NONE)],
        );
        let mut by_letter = app(Focus::Catalog, EditorMode::Normal);
        press_keys(
            &mut by_letter,
            &[
                space,
                KeyEvent::new(KeyCode::Char(letter), KeyModifiers::NONE),
            ],
        );
        assert_eq!(
            by_arrow.focus, by_letter.focus,
            "{arrow:?} and {letter} should agree"
        );
    }
}

/// Styles, not just symbols: the usual `render` helper reads the glyphs
/// and would not notice a theme at all.
fn painted(app: &mut App, w: u16, h: u16) -> Vec<(String, ratatui::style::Style)> {
    let mut t = Terminal::new(TestBackend::new(w, h)).expect("test backend");
    t.draw(|f| draw::draw(f, app)).expect("draw");
    let buf = t.backend().buffer().clone();
    (0..buf.area.height)
        .flat_map(|y| {
            let buf = buf.clone();
            (0..buf.area.width)
                .map(|x| {
                    let c = &buf[(x, y)];
                    (c.symbol().to_string(), c.style())
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The criterion the theme work turns on, checked where it matters: on a
/// drawn frame, not on the struct behind it. Someone with no `[theme]`
/// keeps the terminal they configured, down to the byte.
#[test]
fn a_config_with_no_theme_paints_exactly_what_it_painted_before() {
    let (palette, notes) = crate::ui::theme::Palette::from_config(&crate::config::Theme::default());
    assert_eq!(notes, Vec::<String>::new());

    let mut plain = app(Focus::Catalog, EditorMode::Normal);
    let before = painted(&mut plain, 100, 30);

    let mut configured = app(Focus::Catalog, EditorMode::Normal);
    configured.theme = palette;
    let after = painted(&mut configured, 100, 30);

    assert_eq!(before, after, "an empty [theme] repainted the screen");
}

/// And a named one really does reach the screen — otherwise the test
/// above passes because nothing is themed at all.
#[test]
fn a_named_theme_changes_what_is_painted() {
    let mut plain = app(Focus::Catalog, EditorMode::Normal);
    let before = painted(&mut plain, 100, 30);

    let mut themed = app(Focus::Catalog, EditorMode::Normal);
    let (palette, notes) = crate::ui::theme::Palette::from_config(
        &toml::from_str("name = \"gruvbox-dark\"").expect("valid"),
    );
    assert_eq!(notes, Vec::<String>::new());
    themed.theme = palette;
    let after = painted(&mut themed, 100, 30);

    assert_ne!(before, after, "the theme never reached the frame");
    // the glyphs are the same; only the paint changed
    let glyphs = |v: &[(String, ratatui::style::Style)]| {
        v.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>()
    };
    assert_eq!(glyphs(&before), glyphs(&after), "a theme moved the layout");
}

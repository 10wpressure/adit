//! Focus, quitting, and what the query editor's vim keymap actually does.

use super::*;

#[test]
fn focus_cycles_through_all_three_panes() {
    let f = Focus::Catalog;
    let f = keys::next_focus(f);
    assert!(matches!(f, Focus::Editor));
    let f = keys::next_focus(f);
    assert!(matches!(f, Focus::Results));
    assert!(matches!(keys::next_focus(f), Focus::Catalog));
}
/// Typing `q` must not quit — but only where it is being typed. In the
/// editor's Normal mode `q` is unbound in edtui and free, and the query
/// pane being the one you cannot leave with `q` is a surprise, not a
/// safeguard.
#[test]
fn q_quits_from_the_editor_only_in_normal_mode() {
    for mode in [EditorMode::Insert, EditorMode::Visual, EditorMode::Search] {
        assert!(
            !keys::quits(&app(Focus::Editor, mode), &key('q', false)),
            "q quit while typing in {mode:?}"
        );
    }
    assert!(keys::quits(
        &app(Focus::Editor, EditorMode::Normal),
        &key('q', false)
    ));
}
#[test]
fn q_quits_from_other_panes() {
    assert!(keys::quits(
        &app(Focus::Catalog, EditorMode::Normal),
        &key('q', false)
    ));
    assert!(keys::quits(
        &app(Focus::Results, EditorMode::Normal),
        &key('q', false)
    ));
}
/// `q` closes the picker rather than the application: an overlay that eats
/// the key that would otherwise quit is the least surprising behaviour.
/// Ctrl-C gets out from anywhere, including mid-edit — at once here,
/// because the only SQL around is what adit wrote.
#[test]
fn ctrl_c_quits_at_once_when_nothing_would_be_lost() {
    for focus in [Focus::Catalog, Focus::Editor, Focus::Results] {
        for mode in [EditorMode::Normal, EditorMode::Insert] {
            assert!(keys::quits(&app(focus, mode), &key('c', true)));
        }
    }
}
#[test]
fn sql_round_trips_through_the_editor_buffer() {
    let a = app(Focus::Editor, EditorMode::Normal);
    assert_eq!(a.sql(), "SELECT 1");
}
/// The prompt owns the keyboard: `q` must answer it, not quit the app.
/// `^C` still gets out, here at once: nothing typed would be lost.
#[test]
fn q_does_not_quit_while_a_question_is_pending() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.confirm = Some(Confirm {
        question: "make PRODUCTION x writable?  y / n".into(),
        action: Pending::Reopen(Access::ReadWrite),
    });
    assert!(!keys::quits(&a, &key('q', false)));
    assert!(keys::quits(&a, &key('c', true)));
    assert!(render(&mut a, 100, 24).contains("PRODUCTION"));
}
/// An unfocused pane still shows where its cursor is, but differently, or
/// the chosen row and the focused row are indistinguishable.
#[test]
fn an_unfocused_cursor_is_drawn_more_quietly() {
    let p = theme::Palette::default();
    let focused = p.selection(true);
    let idle = p.selection(false);
    assert_ne!(focused, idle, "both panes claim the keyboard equally");
    assert_ne!(
        idle,
        ratatui::style::Style::default(),
        "the unfocused pane forgot where it was"
    );
}
/// What the query editor's vim keymap actually does, measured by feeding
/// keys to edtui 0.11.7 rather than reading its bindings.
///
/// The missing half is recorded upstream: none of it can be added
/// from out here, because edtui exports the `Action` enum but not the
/// structs its variants hold, so `KeyEventHandler::insert` has nothing to
/// be handed. This test exists so an upgrade that fixes that gets noticed.
#[test]
fn the_editor_keymap_is_what_we_think_it_is() {
    fn ctrl(keys: &str, c: char) -> String {
        let mut a = app(Focus::Editor, EditorMode::Normal);
        a.editor = EditorState::new(Lines::from("hello world"));
        for ch in keys.chars() {
            a.events.on_key_event(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut a.editor,
            );
        }
        a.events.on_key_event(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL),
            &mut a.editor,
        );
        a.sql()
    }

    fn after(keys: &str) -> (String, EditorMode) {
        let mut a = app(Focus::Editor, EditorMode::Normal);
        a.editor = EditorState::new(Lines::from("hello world"));
        for ch in keys.chars() {
            let k = if ch.is_ascii_uppercase() {
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SHIFT)
            } else {
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
            };
            a.events.on_key_event(k, &mut a.editor);
        }
        (a.sql(), a.editor.mode)
    }

    // present, and expected to stay so
    assert_eq!(after("x").0, "ello world", "x");
    assert_eq!(after("dd").0, "", "dd");
    assert_eq!(after("D").0, "", "D");
    assert_eq!(after("A!").0, "hello world!", "A");
    assert_eq!(after("I!").0, "!hello world", "I");
    assert_eq!(after("v").1, EditorMode::Visual, "v");
    assert_eq!(after("o").1, EditorMode::Insert, "o");

    // redo is ^r, as in vim. edtui's README says plain `r` redoes; it does
    // not, which is what leaves `r` free for its vim meaning.
    assert_eq!(ctrl("xu", 'r'), "ello world", "^r no longer redoes");
    assert_eq!(
        after("xur").0,
        "hello world",
        "plain r started doing something"
    );

    // absent. Asserted so the day edtui grows them, this test fails and
    // says so, rather than the gap quietly outliving the reason for it.
    assert_eq!(after("rz").0, "hello world", "r gained a binding upstream");
    assert_eq!(after("R").1, EditorMode::Normal, "R gained a Replace mode");
    assert_eq!(after("C").0, "hello world", "C gained a binding upstream");
    assert_eq!(after("~").0, "hello world", "~ gained a binding upstream");
}

fn leader(a: &mut App, c: char) {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));
    for key in [' ', c] {
        keys::handle_key(
            a,
            KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE),
            &reg,
            &tx,
        );
    }
}

/// One grouping mechanism. Space is normal-mode only, as in vim.
#[test]
fn the_leader_moves_between_panes_over_the_real_layout() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    leader(&mut a, 'l');
    assert_eq!(a.focus, Focus::Editor, "catalog is left of the editor");
    leader(&mut a, 'j');
    assert_eq!(a.focus, Focus::Results, "results sit under the editor");
    leader(&mut a, 'h');
    assert_eq!(a.focus, Focus::Catalog, "the catalog spans both rows");
}

/// A direction with no pane there does nothing. Wrapping would turn a miss
/// into a jump across the screen.
#[test]
fn a_direction_with_no_pane_is_a_no_op() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    for dir in ['h', 'j', 'k'] {
        leader(&mut a, dir);
        assert_eq!(a.focus, Focus::Catalog, "{dir} moved off the catalog");
    }
}

/// Space is a character while typing, and must not open the menu.
#[test]
fn space_is_text_in_insert_mode() {
    let (tx, _rx) = mpsc::channel::<Msg>(8);
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));
    let mut a = app(Focus::Editor, EditorMode::Insert);
    a.editor = EditorState::new(Lines::from("SELECT"));
    // EditorState::new resets to Normal, so say it after replacing the buffer
    a.editor.mode = EditorMode::Insert;
    keys::handle_key(
        &mut a,
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
        &reg,
        &tx,
    );
    assert!(!a.leader, "the leader opened while typing");
    // inserted at the cursor, which starts at the beginning of the buffer
    assert_eq!(a.sql(), " SELECT", "the space was eaten");
}

/// An unbound key cancels rather than doing something surprising.
#[test]
fn an_unknown_leader_key_does_nothing() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    leader(&mut a, 'z');
    assert!(!a.leader);
    assert_eq!(a.focus, Focus::Catalog);
}

/// The bindings that were swallowed by tmux and Zellij now have a
/// spelling that reaches us.  is no longer among them: with every
/// connection a row in the tree there is nothing to pick between.
#[test]
fn the_leader_reaches_the_commands_the_chords_could_not() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    leader(&mut a, 'q');
    assert!(a.quit, "space-q should quit");
}

/// The rule the whole design turns on: `u` undoes a character, never
/// a whole buffer. One key doing both, chosen by state nobody can
/// see, is the worst available outcome.
#[test]
fn u_still_undoes_a_character_not_the_history() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.editor = EditorState::new(Lines::from("hello world"));
    // a query in the history, so there is something `u` could wrongly reach
    press(&mut a, " ]");
    a.history.remember("SELECT 1", "ch-dev");

    press(&mut a, "x"); // delete one character
    assert_eq!(a.sql(), "ello world");
    press(&mut a, "u");
    assert_eq!(a.sql(), "hello world", "u should restore the character");
    assert_ne!(a.sql(), "SELECT 1", "u reached into the history");
}

/// Stepping back and forward returns exactly what was there,
/// including a draft that was never run.
#[test]
fn the_leader_steps_through_whole_buffers_and_back_to_the_draft() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.history.remember("SELECT 1", "ch-dev");
    a.history.remember("SELECT 2", "ch-dev");
    a.editor = EditorState::new(Lines::from("half written"));

    press(&mut a, " [");
    assert_eq!(a.sql(), "SELECT 2");
    press(&mut a, " [");
    assert_eq!(a.sql(), "SELECT 1");
    press(&mut a, " ]");
    assert_eq!(a.sql(), "SELECT 2");
    press(&mut a, " ]");
    assert_eq!(a.sql(), "half written", "the unrun draft was lost");
}

/// A recalled query must not be treated as adit's own autofill, or
/// opening a table would quietly replace it.
#[test]
fn a_recalled_query_is_not_overwritten_by_opening_a_table() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.history.remember("SELECT recalled", "ch-dev");
    a.wrote();

    press(&mut a, " [");
    assert_eq!(a.sql(), "SELECT recalled");
    assert!(
        !a.replaceable(),
        "a recalled query is not adit's to replace"
    );
}

/// Running a query is what puts it in the history. Nothing covered
/// that wiring — the tests above filled the ring by hand, so removing
/// the call from `start_query` broke nothing.
#[tokio::test]
async fn running_a_query_is_what_records_it() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.editor = EditorState::new(Lines::from("SELECT 41 + 1"));
    assert!(a.history.is_empty());

    press_keys(&mut a, &[key('e', true)]);
    assert_eq!(a.history.len(), 1, "^E should have recorded it");

    a.editor = EditorState::new(Lines::from("something else"));
    press(&mut a, " [");
    assert_eq!(a.sql(), "SELECT 41 + 1");
}

#[tokio::test]
async fn alt_enter_skips_blank_and_comment_only_visual_selections() {
    let alt_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
    for sql in [
        "SELECT 1;\n\nSELECT 2;",
        "SELECT 1;\n\n",
        "SELECT 1;\n \nSELECT 2;",
        "SELECT 1;\n-- comment\nSELECT 2;",
    ] {
        for (visual, modifiers) in [('v', KeyModifiers::NONE), ('V', KeyModifiers::SHIFT)] {
            let mut a = holding(sql);
            press(&mut a, "j");
            assert_eq!(a.editor.cursor.row, 1, "{sql:?}");
            press_keys(&mut a, &[KeyEvent::new(KeyCode::Char(visual), modifiers)]);
            assert_eq!(a.editor.mode, EditorMode::Visual, "{visual}");
            assert!(a.editor.selection.is_some(), "{visual}");

            press_keys(&mut a, &[alt_enter]);
            assert_eq!(a.status, "nothing to run", "{visual} on {sql:?}");
            assert!(a.history.is_empty() && a.running.is_none());
        }
    }
}

#[tokio::test]
async fn alt_enter_runs_the_utf8_selection_and_ctrl_e_runs_the_buffer() {
    let sql = "SELECT 'é';\nSELECT '東京';\nSELECT 3;";
    let mut a = holding(sql);
    let alt_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
    press(&mut a, "j$v0");
    assert_eq!(a.editor.mode, EditorMode::Visual);
    press_keys(&mut a, &[alt_enter]);
    assert_eq!(a.sql(), sql);
    assert_eq!(a.history.back("", "ch-dev").unwrap().sql, "SELECT '東京'");

    press_keys(&mut a, &[key('e', true)]);
    assert_eq!(a.history.back("", "ch-dev").unwrap().sql, sql);
}

#[tokio::test]
async fn alt_enter_refuses_multiple_selected_statements_and_runs_at_the_insert_cursor() {
    let mut a = holding("SELECT 1;\nSELECT 2;");
    let alt_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
    press(&mut a, "vj$");
    press_keys(&mut a, &[alt_enter]);
    assert_eq!(a.status, "select one complete SQL statement");
    assert!(a.history.is_empty() && a.running.is_none());

    press(&mut a, "\u{1b}i");
    assert_eq!(a.editor.mode, EditorMode::Insert);
    press_keys(&mut a, &[alt_enter]);
    assert_eq!(a.editor.mode, EditorMode::Insert);
    assert_eq!(a.history.back("", "ch-dev").unwrap().sql, "SELECT 2");
}

/// The editor holding `text`, cursor at the start, in Normal mode.
fn holding(text: &str) -> App {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.editor = EditorState::new(Lines::from(text));
    a
}

/// `f`, `t`, `F` and `T` wait for a character, and `q` is a character
/// like any other: `fq` finds the next `q`. It used to quit, and take
/// every buffer with it.
#[test]
fn q_after_a_motion_that_waits_for_a_character_is_that_character() {
    let mut a = holding("select q, 1 from t");
    assert!(!press(&mut a, "fq"), "fq quit");
    assert_eq!(a.editor.cursor.col, 7, "fq did not find the q");

    let mut a = holding("select q, 1 from t");
    assert!(!press(&mut a, "dfq"), "dfq quit");
    assert_eq!(a.sql(), ", 1 from t");

    for keys in ["tq", "dtq", "cfq", "ctq", "$Fq", "$Tq"] {
        let mut a = holding("select q, 1 from t");
        assert!(!press(&mut a, keys), "{keys} quit");
    }
}

/// Waiting ends with the character: the next `q` is a `q` again.
#[test]
fn q_quits_again_once_the_character_is_given() {
    assert!(press(&mut holding("select q"), "fqq"));
}

/// `d` waits for the rest of a command; `q` gives it up, as in vim, and
/// the `q` after that quits.
#[test]
fn q_gives_up_a_half_typed_command() {
    let mut a = holding("select q");
    assert!(!press(&mut a, "dq"), "dq quit");
    assert_eq!(a.sql(), "select q", "dq changed the text");
    assert!(press(&mut a, "q"), "the waiting was never cleared");
}

/// Space is the character after `f`, not the leader: SQL is mostly words
/// with spaces between them.
#[test]
fn space_after_f_is_found_not_the_leader() {
    let mut a = holding("select q");
    press(&mut a, "f ");
    assert!(!a.leader, "f<space> opened the leader");
    assert_eq!(a.editor.cursor.col, 6);
}

/// Esc gives up an `f` in the editor rather than cancelling a query, or
/// the `f` stays waiting and eats the next key.
#[test]
fn esc_gives_up_an_f_and_the_next_key_is_a_command() {
    let mut a = holding("select q\nfrom t");
    press_keys(
        &mut a,
        &[
            key_for('f'),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        ],
    );
    assert!(!press(&mut a, "j"));
    assert_eq!(
        a.editor.cursor.row, 1,
        "j was taken as the character to find"
    );
}

/// The character after `f` is text, so a Cyrillic one is found as typed
/// rather than read as the key it shares with a command.
#[test]
fn a_cyrillic_character_after_f_is_not_translated() {
    let mut a = holding("select 'й', q");
    press(&mut a, "fй");
    assert_eq!(a.editor.cursor.col, 8, "fй was read as fq");
}

/// edtui has no `F` or `T`. Their character is dropped, not read as a
/// command — a vim user's `Fq` must not quit — and the status says why
/// nothing moved.
#[test]
fn an_unsupported_backward_find_drops_its_character() {
    for keys in ["Fq", "Tq", "dFq", "cTq"] {
        let mut a = holding("select q");
        assert!(!press(&mut a, keys), "{keys} quit");
        assert_eq!(a.sql(), "select q", "{keys} changed the text");
    }
    let mut a = holding("select q");
    press(&mut a, "F");
    assert!(a.status.contains("not supported"), "{}", a.status);
    press(&mut a, "q");
    assert!(press(&mut a, "q"), "the next q after that should quit");
}

fn ctrl_c(a: &mut App) {
    press_keys(a, &[key('c', true)]);
}

fn asked_to_quit(a: &App) -> bool {
    a.confirm
        .as_ref()
        .is_some_and(|c| matches!(c.action, Pending::Quit))
}

/// Buffers live in memory only, so `^C` over SQL someone typed asks
/// first. `n` keeps it; `y` quits.
#[test]
fn ctrl_c_asks_before_losing_typed_sql() {
    for mode in [EditorMode::Normal, EditorMode::Insert] {
        let mut a = holding("select mine");
        a.editor.mode = mode;
        assert!(!keys::quits(&a, &key('c', true)), "quit over typed SQL");
        ctrl_c(&mut a);
        assert!(asked_to_quit(&a), "did not ask in {mode:?}");
        assert!(render(&mut a, 100, 24).contains("quit? a buffer holds SQL"));

        press(&mut a, "n");
        assert!(!a.quit && a.confirm.is_none());
        assert_eq!(a.sql(), "select mine");

        ctrl_c(&mut a);
        press(&mut a, "y");
        assert!(a.quit, "y did not quit");
    }
}

/// Closing the terminal or the pane sends SIGHUP, and its default ended
/// adit where it stood, leaving a secret helper waiting on a prompt
/// running in its own group. Taken as a quit instead, so the way out runs;
/// SIGINT too, which in a raw terminal only comes from outside. While the
/// loop takes them, `main`'s watcher leaves them alone, and takes them
/// back once it is gone. Sent to this process only once the handler is in
/// place, which then keeps it: nothing else in the test binary minds.
#[cfg(unix)]
#[tokio::test]
async fn a_hangup_terminate_or_interrupt_ends_the_loop_as_a_quit_does() {
    use rustix::process::{Signal, getpid, kill_process};
    for signal in [Signal::HUP, Signal::TERM, Signal::INT] {
        let mut hangup = Hangup::new();
        assert!(crate::ui::takes_signals(), "the watcher was not told");
        kill_process(getpid(), signal).expect("signal");
        tokio::time::timeout(std::time::Duration::from_secs(5), hangup.next())
            .await
            .unwrap_or_else(|_| panic!("{signal:?} did not end the loop"));
        drop(hangup);
        assert!(
            !crate::ui::takes_signals(),
            "the watcher was not given them back"
        );
    }
}

/// `^C` twice gets out of anything: the second answers the first.
#[test]
fn ctrl_c_twice_quits() {
    let mut a = holding("select mine");
    ctrl_c(&mut a);
    assert!(keys::quits(&a, &key('c', true)));
}

/// What `␣w` has just written is not lost by quitting.
#[test]
fn ctrl_c_does_not_ask_about_sql_written_to_a_file() {
    let mut a = holding("select mine");
    a.saved_sql = a.sql();
    assert!(keys::quits(&a, &key('c', true)));
}

/// SQL left in another connection's buffer counts as much as the one on
/// screen.
#[test]
fn ctrl_c_counts_buffers_parked_on_other_connections() {
    let mut a = holding("select mine");
    // the new connection's buffer is a copy adit made, and so its own
    a.swap_buffer("pg-dev");
    assert_eq!(a.unsaved(), 1, "the parked buffer was not counted");
    assert!(!keys::quits(&a, &key('c', true)));
    a.editor = EditorState::new(Lines::from("select theirs too"));
    ctrl_c(&mut a);
    let question = &a.confirm.as_ref().expect("asked").question;
    assert!(question.contains("2 buffers"), "{question}");
}

/// `^C` is what people press to get out of a question, so during another
/// one it asks to quit rather than quitting.
#[test]
fn ctrl_c_during_another_question_asks_to_quit() {
    let mut a = holding("select mine");
    a.confirm = Some(Confirm {
        question: "close tab 2? ␣[ brings the query back  y / n".into(),
        action: Pending::CloseTab,
    });
    assert!(!keys::quits(&a, &key('c', true)));
    ctrl_c(&mut a);
    assert!(asked_to_quit(&a));
}

/// Nor can the picker swallow it: the question is drawn over it.
#[tokio::test]
async fn ctrl_c_asks_over_the_picker() {
    let mut a = holding("select mine");
    press(&mut a, " f");
    assert!(a.picker.is_some(), "the picker did not open");
    ctrl_c(&mut a);
    assert!(asked_to_quit(&a));
    assert!(render(&mut a, 100, 24).contains("quit?"));
}

/// From a real start, with nothing typed, there is nothing to lose: the
/// placeholder is adit's, and so is the copy a second connection gets.
#[test]
fn ctrl_c_on_a_fresh_start_quits_at_once() {
    let mut a = crate::ui::build_app("ch-dev", crate::ui::Settings::default(), &[], None, None);
    assert_eq!(a.unsaved(), 0, "the placeholder counted as typed");
    assert!(keys::quits(&a, &key('c', true)));
    a.swap_buffer("pg-dev");
    assert_eq!(a.unsaved(), 0, "a connection's untouched copy counted");
}

/// `--sql` and `--sql-file` text exists outside adit, so quitting over
/// it untouched loses nothing; once edited, it is the user's.
#[test]
fn ctrl_c_over_startup_sql_asks_only_once_it_is_edited() {
    let mut a = crate::ui::build_app(
        "ch-dev",
        crate::ui::Settings {
            initial_sql: Some("select 'from a file'".into()),
            ..crate::ui::Settings::default()
        },
        &[],
        None,
        None,
    );
    assert_eq!(a.unsaved(), 0);
    a.swap_buffer("pg-dev");
    assert_eq!(a.unsaved(), 0, "the parked original counted");
    a.editor = EditorState::new(Lines::from("select 'edited'"));
    assert_eq!(a.unsaved(), 1);
}

/// `^C` backs out of a half-typed leader too, and the leader does not
/// survive the question to take the key after the answer.
#[test]
fn ctrl_c_after_the_leader_leaves_no_leader_pending() {
    let mut a = holding("select mine");
    press(&mut a, " ");
    assert!(a.leader);
    ctrl_c(&mut a);
    press(&mut a, "n");
    assert!(!a.leader, "the leader outlived the question");
    press(&mut a, "t");
    assert_eq!(a.tab_position(), (1, 1), "t ran as a leader command");
}

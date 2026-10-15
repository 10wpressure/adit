//! `a`, `e` and `E` in the catalog, through the real key path.
//!
//! `ui::form` tests the rows in isolation and `config_edit` tests the
//! writing. These test that the keys reach them, that the form owns the
//! keyboard while it is up, and that nothing types a password into a file.

use super::*;
use crate::config_edit::Source;
use crate::ui::form::Field;

fn form(a: &App) -> &crate::ui::form::Form {
    a.form.as_ref().expect("the form should be open")
}

#[test]
fn a_opens_an_empty_form_in_the_catalog() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    assert_eq!(form(&a).editing, None);
    assert_eq!(form(&a).current(), Field::Name);
}

/// The form is a stack of text fields over the whole application, so it
/// answers before the pane under it does.
#[test]
fn the_form_owns_the_keyboard_while_it_is_up() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");

    // `q` is a letter in a profile name
    assert!(!keys::quits(&a, &key('q', false)));
    press(&mut a, "q");
    assert_eq!(form(&a).draft.name, "q");

    // and `␣` does not open the leader on a text row
    press(&mut a, " ");
    assert!(!a.leader, "the leader opened while typing a name");
    assert_eq!(form(&a).draft.name, "q ");
}

/// But on a row that is a choice rather than a field, space is how you
/// change it — unambiguous precisely because those rows take no text.
#[test]
fn space_cycles_a_choice_row() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Tab)]);
    assert_eq!(form(&a).current(), Field::Backend);

    let before = form(&a).value(Field::Backend);
    press(&mut a, " ");
    assert!(!a.leader, "the leader opened on a choice row");
    assert_ne!(form(&a).value(Field::Backend), before);
}

#[test]
fn tab_and_shift_tab_walk_the_rows() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Tab)]);
    assert_eq!(form(&a).current(), Field::Backend);
    press_keys(&mut a, &[KeyEvent::from(KeyCode::BackTab)]);
    assert_eq!(form(&a).current(), Field::Name);
}

#[test]
fn esc_closes_without_saving() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    press(&mut a, "x");
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Esc)]);
    assert!(a.form.is_none());
}

/// A refused save keeps what was typed: it is something to correct, not
/// something to retype.
#[tokio::test]
async fn a_refused_save_keeps_the_form_and_says_why() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    // no name, no url
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);

    assert!(a.form.is_some(), "the form closed on an invalid draft");
    assert!(
        form(&a)
            .error
            .as_deref()
            .is_some_and(|e| e.contains("name")),
        "{:?}",
        form(&a).error
    );
    assert!(!a.saving, "it should not have started a connection attempt");
}

/// The thing the config design exists to prevent, at the one place a
/// person would try it.
#[tokio::test]
async fn a_url_with_a_password_is_refused_before_anything_is_written() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    press(&mut a, "prod");
    press_keys(
        &mut a,
        &[KeyEvent::from(KeyCode::Tab), KeyEvent::from(KeyCode::Tab)],
    );
    assert_eq!(form(&a).current(), Field::Url);
    press(&mut a, "postgres://me:hunter2@db.example:5432/app");

    press_keys(&mut a, &[KeyEvent::from(KeyCode::Enter)]);
    assert!(a.form.is_some());
    let why = form(&a).error.clone().expect("it should refuse");
    assert!(why.contains("db.example"), "{why}");
    assert!(!a.saving, "a connection attempt was started anyway");
}

/// The form renders what it wants, and says what it will not take.
#[test]
fn the_form_says_it_stores_a_reference_not_a_password() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    let screen = render(&mut a, 120, 40);
    assert!(screen.contains("new profile"), "{screen}");
    assert!(screen.contains("password from"), "{screen}");
    assert!(
        screen.contains("never the password"),
        "the form does not say what it will not take:\n{screen}"
    );
    // and nowhere is there a row that would take one. Checked against the
    // rows rather than the rendered text: the paragraph pads every line
    // with spaces, so a naive search for "password  " matches the sentence
    // above — which is how this assertion failed when it was first written.
    let labels: Vec<&str> = form(&a)
        .fields()
        .iter()
        .map(|f| f.label(&form(&a).draft))
        .collect();
    assert!(
        !labels.contains(&"password"),
        "there is a row that would take a password: {labels:?}"
    );
}

/// Choosing a source adds the row that holds it, and the row says which
/// kind of thing it wants.
#[test]
fn choosing_a_source_adds_a_labelled_row() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    while form(&a).current() != Field::Secret {
        press_keys(&mut a, &[KeyEvent::from(KeyCode::Tab)]);
    }
    press(&mut a, " ");
    assert_eq!(form(&a).draft.secret, Source::Command(String::new()));

    let screen = render(&mut a, 120, 40);
    assert!(screen.contains("command"), "{screen}");
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Tab)]);
    assert_eq!(form(&a).current(), Field::SecretValue);
    press(&mut a, "gopass show -o db/x");
    assert_eq!(
        form(&a).draft.secret,
        Source::Command("gopass show -o db/x".into())
    );
}

/// `E` deletes a profile off disk, so it asks first — the one key in this
/// pane that does, since `x` only lets go of a socket.
#[test]
fn capital_e_asks_before_deleting_a_profile() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.workspace.state.select(Some(0));
    press_catalog(&mut a, "E");
    let q = a.confirm.as_ref().expect("it should ask").question.clone();
    assert!(q.contains("delete the profile"), "{q}");
    assert!(q.contains("ch-dev"), "{q}");
}

/// A save that is out must not be started twice by an impatient return.
#[tokio::test]
async fn a_second_return_while_saving_is_ignored() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    a.saving = true;
    press(&mut a, "x");
    assert_eq!(form(&a).draft.name, "", "a keystroke went in mid-save");

    // but esc still gets you out
    press_keys(&mut a, &[KeyEvent::from(KeyCode::Esc)]);
    assert!(a.form.is_none());
}

/// A save that failed leaves the form open with the message in it, and
/// clears the in-flight flag so it can be tried again.
#[test]
fn a_failed_save_reopens_for_correction() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    a.saving = true;
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::ProfileSaved(Err("connection refused".into()))),
    );
    assert!(!a.saving);
    assert!(a.form.is_some(), "it closed on a failure");
    assert_eq!(form(&a).error.as_deref(), Some("connection refused"));
}

#[test]
fn a_successful_save_closes_the_form() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    press_catalog(&mut a, "a");
    a.saving = true;
    let g = a.origin("ch-dev");
    apply_t(
        &mut a,
        Msg::Work(g, Work::ProfileSaved(Ok("pg-new".into()))),
    );
    assert!(!a.saving);
    assert!(a.form.is_none());
    assert!(a.status.contains("pg-new"), "{}", a.status);
}

/// `--sql` seeds the editor. The text is the caller's, so opening a table
/// must insert beside it rather than replace it — only the placeholder
/// adit writes itself is replaceable.
#[test]
fn a_supplied_statement_seeds_the_editor_as_the_users_own_text() {
    let seeded = crate::ui::build_app(
        "ch-dev",
        crate::ui::Settings {
            initial_sql: Some("SELECT seeded".into()),
            ..crate::ui::Settings::default()
        },
        &[],
        None,
        None,
    );
    assert_eq!(seeded.sql(), "SELECT seeded");
    assert!(
        !seeded.replaceable(),
        "text the caller supplied must not be adit's to replace"
    );

    let plain = crate::ui::build_app("ch-dev", crate::ui::Settings::default(), &[], None, None);
    assert_eq!(plain.sql(), "SELECT 1");
    assert!(plain.replaceable(), "the placeholder is adit's to replace");
}

/// `␣p` used to print the config path and a profile count — a fact nobody
/// pressed a key to learn. It hands the terminal to the editor now.
#[test]
fn space_p_asks_for_the_editor_rather_than_printing_a_path() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    // the real config path exists on this machine or it does not; the
    // branch under test is the one where it does, so point at a file we
    // know is there
    assert!(!a.edit_config);
    press(&mut a, " p");

    if crate::config::Config::path().exists() {
        assert!(a.edit_config, "it did not ask for the editor");
        assert!(
            !a.status.contains("profiles ·"),
            "it still prints the old fact: {}",
            a.status
        );
    } else {
        // no config: the offer to write one, which is the other branch
        assert!(a.confirm.is_some(), "it should offer to create one");
    }
}

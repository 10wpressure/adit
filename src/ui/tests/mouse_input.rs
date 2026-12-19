use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

fn send(a: &mut App, kind: MouseEventKind, column: u16, row: u16, modifiers: KeyModifiers) {
    let reg = Arc::new(Mutex::new(crate::conn::Registry::new(
        crate::config::Config::default(),
    )));
    let (tx, _rx) = mpsc::channel(8);
    super::super::mouse::handle(
        a,
        MouseEvent {
            kind,
            column,
            row,
            modifiers,
        },
        &reg,
        &tx,
    );
}

fn click(a: &mut App, column: u16, row: u16) {
    send(
        a,
        MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        KeyModifiers::NONE,
    );
}

#[tokio::test]
async fn mouse_focus_and_tabs_use_the_drawn_regions() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.tab(TabAction::New);
    let screen = render(&mut a, 100, 30);
    for (area, action) in &a.mouse.tabs {
        let TabAction::Go(n) = action else {
            panic!("mouse controls appeared with capture disabled");
        };
        assert_eq!(
            screen
                .lines()
                .nth(usize::from(area.y))
                .unwrap()
                .chars()
                .nth(usize::from(area.x + 1)),
            n.to_string().chars().next()
        );
    }
    let catalog = a.mouse.catalog;
    click(&mut a, catalog.x + 1, catalog.y + 1);
    assert_eq!(a.focus, Focus::Editor, "disabled mouse changed focus");
    a.mouse.enabled = true;
    click(&mut a, catalog.x, catalog.y);
    assert_eq!(a.focus, Focus::Catalog);
    let results = a.mouse.results;
    click(&mut a, results.x + 1, results.y + 1);
    assert_eq!(a.focus, Focus::Results);
    let (first, _) = a.mouse.tabs[0];
    click(&mut a, first.x + 1, first.y);
    assert_eq!(a.tab_position(), (1, 2));
    assert_eq!(a.focus, Focus::Editor);
    send(
        &mut a,
        MouseEventKind::Down(MouseButton::Left),
        catalog.x,
        catalog.y,
        KeyModifiers::SHIFT,
    );
    assert_eq!(a.focus, Focus::Editor, "shift click was consumed");
    a.confirm = Some(Confirm {
        question: "stay?".into(),
        action: Pending::Quit,
    });
    click(&mut a, catalog.x, catalog.y);
    assert_eq!(a.focus, Focus::Editor, "click went through an overlay");
    render(&mut a, 38, 8);
    assert!(
        a.mouse
            .tabs
            .iter()
            .all(|(r, _)| r.right() < a.mouse.editor.right())
    );
}

fn click_tab(a: &mut App, width: u16, action: TabAction, label: char) {
    let screen = render(a, width, 16);
    let (area, _) = a.mouse.tabs.iter().find(|(_, act)| *act == action).unwrap();
    let (x, y) = (area.x + 1, area.y);
    assert_eq!(
        screen
            .lines()
            .nth(usize::from(y))
            .unwrap()
            .chars()
            .nth(usize::from(x)),
        Some(label),
        "{screen}"
    );
    click(a, x, y);
}

#[test]
fn mouse_tab_controls_follow_the_drawn_title_and_preserve_close_guards() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.mouse.enabled = true;
    click_tab(&mut a, 55, TabAction::Close, '×');
    assert_eq!(a.tab_position(), (1, 1));
    assert!(a.status.contains("last tab"));

    click_tab(&mut a, 55, TabAction::New, '+');
    assert_eq!(a.tab_position(), (2, 2));
    a.editor = EditorState::new(Lines::from("SELECT 2"));
    let origin = a.invalidate(&a.active.clone());
    let closed = a.current_tab_id();
    click_tab(&mut a, 100, TabAction::New, '+');
    a.editor = EditorState::new(Lines::from("SELECT 3"));
    click_tab(&mut a, 55, TabAction::Go(2), '2');
    assert_eq!(a.sql(), "SELECT 2");

    click_tab(&mut a, 55, TabAction::Close, '×');
    assert!(a.confirm.as_ref().unwrap().question.contains("close tab 2"));
    press(&mut a, "n");
    assert_eq!(a.tab_position(), (2, 3));
    click_tab(&mut a, 100, TabAction::Close, '×');
    press(&mut a, "y");
    assert_eq!(a.tab_numbers(), [1, 3]);
    click_tab(&mut a, 100, TabAction::Go(3), '3');
    assert_eq!(a.sql(), "SELECT 3");

    click_tab(&mut a, 55, TabAction::New, '+');
    assert_eq!(a.tab_position(), (2, 3));
    let result = QueryResult {
        columns: vec![("v".into(), "text".into())],
        rows: vec![vec!["late".into()]],
        ..Default::default()
    };
    apply_t(
        &mut a,
        Msg::Work(origin, query_reply("fixture", closed, Ok(result))),
    );
    assert!(a.status.contains("dropped"));
    assert_eq!(a.result.rows.len(), 0);
}

#[tokio::test]
async fn tree_click_selects_and_double_click_opens_without_connecting_on_selection() {
    let mut a = app(Focus::Editor, EditorMode::Normal);
    a.mouse.enabled = true;
    render(&mut a, 100, 20);
    let area = a.mouse.catalog;
    click(&mut a, area.x + 2, area.y + 1);
    assert_eq!(a.workspace.selected(), 0);
    assert!(
        !a.workspace.is_expanded("ch-dev"),
        "selection opened the row"
    );
    click(&mut a, area.x + 2, area.y + 1);
    assert!(
        a.workspace.is_expanded("ch-dev"),
        "double click did not open"
    );
    a.mouse.last_click = None;
    click(&mut a, area.x + 2, area.y + 1);
    press(&mut a, "j");
    click(&mut a, area.x + 2, area.y + 1);
    assert!(
        a.workspace.is_expanded("ch-dev"),
        "a key between clicks was ignored"
    );
    click(&mut a, area.x + 2, area.y + 2);
    assert!(
        !a.workspace.is_expanded("pg-prod"),
        "clicking another row opened it"
    );
    let id = a.workspace.rows()[0].id.clone();
    a.mouse.last_click = Some((
        std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap(),
        id,
    ));
    click(&mut a, area.x + 2, area.y + 1);
    assert!(
        a.workspace.is_expanded("ch-dev"),
        "a late second click opened the row"
    );
    assert!(!a.busy, "a simple selection started work");
}

#[test]
fn a_filtered_group_stays_visible_when_folded_with_the_mouse() {
    let mut a = app(Focus::Catalog, EditorMode::Normal);
    a.mouse.enabled = true;
    a.profiles[1].group = Some(crate::conn::GroupRow {
        name: "sandbox".into(),
        rank: 0,
        production: false,
        read_only: false,
    });
    press_catalog(&mut a, "/pg-prod");
    assert!(render(&mut a, 80, 14).contains("▾ sandbox"));
    let area = a.mouse.catalog;
    click(&mut a, area.x + 3, area.y + 1);
    click(&mut a, area.x + 3, area.y + 1);
    assert!(render(&mut a, 80, 14).contains("▸ sandbox"));
    click(&mut a, area.x + 1, area.y + 1);
    assert!(render(&mut a, 80, 14).contains("▾ sandbox"));
    assert_eq!(a.workspace.rows()[1].profile, "pg-prod");
    assert!(!a.busy);
    assert!(a.switching_to.is_none());
}

#[tokio::test]
async fn wheel_scrolls_both_viewports_and_tree_click_uses_the_visible_offset() {
    let result = QueryResult {
        rows: (0..100).map(|i| vec![i.to_string()]).collect(),
        columns: vec![("n".into(), "int".into())],
        ..Default::default()
    };
    let mut a = app_with(Focus::Editor, EditorMode::Normal, result);
    a.mouse.enabled = true;
    a.profiles = (0..40)
        .map(|i| ProfileRow {
            name: format!("p{i:02}"),
            production: false,
            target: String::new(),
            group: Some(crate::conn::GroupRow {
                name: format!("g{i:02}"),
                rank: i,
                production: false,
                read_only: false,
            }),
        })
        .collect();
    render(&mut a, 100, 20);
    let results = a.mouse.results;
    send(
        &mut a,
        MouseEventKind::ScrollDown,
        results.x + 2,
        results.y + 2,
        KeyModifiers::NONE,
    );
    assert_eq!((a.row, a.row_offset), (3, 3));
    send(
        &mut a,
        MouseEventKind::ScrollUp,
        results.x + 2,
        results.y + 2,
        KeyModifiers::NONE,
    );
    assert_eq!((a.row, a.row_offset), (0, 0));
    let catalog = a.mouse.catalog;
    send(
        &mut a,
        MouseEventKind::ScrollDown,
        catalog.x + 2,
        catalog.y + 2,
        KeyModifiers::NONE,
    );
    assert_eq!(a.workspace.state.offset(), 3);
    render(&mut a, 100, 20);
    let offset = a.workspace.state.offset();
    click(&mut a, catalog.x + 2, catalog.y + 2);
    assert_eq!(a.workspace.selected(), offset + 1);
    assert!(!a.workspace.is_group_collapsed("g02"));
    click(&mut a, catalog.x + 1, catalog.y + 2);
    assert!(a.workspace.is_group_collapsed("g02"));
    assert!(render(&mut a, 100, 20).contains("▸ g02"));
    send(
        &mut a,
        MouseEventKind::ScrollUp,
        catalog.x + 2,
        catalog.y + 2,
        KeyModifiers::NONE,
    );
    assert_eq!(a.workspace.state.offset(), 0);
}

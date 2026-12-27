//! Frame cost and bytes on the wire. These guard regressions that made
//! typing visibly slow, so they compare shapes rather than assert a
//! wall-clock number that would differ on another machine.

use super::*;
use ratatui::{TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect};

/// Regression guard. A `Min` constraint per column made ratatui's layout
/// solver superlinear: 30 columns took 808 ms per frame and 40 never
/// returned, freezing the whole app inside a single `draw()`.
#[test]
fn wide_results_render_fast() {
    use std::time::{Duration, Instant};
    for cols in [10usize, 40, 120] {
        let r = QueryResult {
            columns: (0..cols)
                .map(|i| (format!("col_{i}"), "String".into()))
                .collect(),
            rows: (0..200)
                .map(|row| (0..cols).map(|c| format!("v{row}_{c}")).collect())
                .collect(),
            ..Default::default()
        };
        let mut a = app_with(Focus::Results, EditorMode::Normal, r);
        let t0 = Instant::now();
        let _ = render(&mut a, 160, 40);
        let took = t0.elapsed();
        assert!(
            took < Duration::from_millis(150),
            "{cols} columns took {took:?}; layout has regressed"
        );
    }
}
/// A frame must cost the same whether the query returned two hundred rows
/// or ten thousand. It did not: ratatui's `Table` materialises every row it
/// is handed, so building all of them cost 95 ms a frame in a debug build —
/// a keystroke you could watch arrive.
#[test]
fn a_frame_costs_the_same_however_much_came_back() {
    use std::time::Instant;

    fn frame_cost(rows: usize) -> std::time::Duration {
        let r = QueryResult {
            columns: (0..12)
                .map(|i| (format!("col_{i}"), "String".into()))
                .collect(),
            rows: (0..rows)
                .map(|n| (0..12).map(|c| format!("value_{n}_{c}")).collect())
                .collect(),
            ..Default::default()
        };
        let mut a = app_with(Focus::Editor, EditorMode::Insert, r);
        let _ = render(&mut a, 200, 50);
        let t0 = Instant::now();
        for _ in 0..5 {
            let _ = render(&mut a, 200, 50);
        }
        t0.elapsed() / 5
    }

    let small = frame_cost(200);
    let large = frame_cost(10_000);
    // generous, because this runs on whatever the machine is doing at the
    // time; the regression it guards was fiftyfold
    assert!(
        large < small * 4,
        "ten thousand rows cost {large:?} against {small:?} for two hundred: \
         the whole result is being drawn again"
    );
}
/// Scrolling past the window has to move it, or `G` on a long result shows
/// the top while claiming the bottom is selected.
#[test]
fn the_window_follows_the_cursor() {
    let r = QueryResult {
        columns: vec![("c".into(), "T".into())],
        rows: (0..100).map(|i| vec![i.to_string()]).collect(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    a.visible_rows = 10;

    a.select_row(50);
    assert!(
        a.row_offset <= 50 && 50 < a.row_offset + 10,
        "offset {}",
        a.row_offset
    );

    a.select_row(0);
    assert_eq!(a.row_offset, 0);

    // G, clamped to the last row rather than running off the end
    a.select_row(usize::MAX);
    assert_eq!(a.row, 99);
    assert!(a.row_offset <= 99 && 99 < a.row_offset + 10);
}

// Keep real escape sequences while measuring the same grid on hosts without a TTY.
fn recording_terminal(tap: &Tap) -> Terminal<CrosstermBackend<Tap>> {
    Terminal::with_options(
        CrosstermBackend::new(tap.clone()),
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, 120, 36)),
        },
    )
    .expect("backend")
}

/// Typing must not pay for the results pane.
///
/// Both panes draw server-supplied text and so are re-sent whole rather
/// than diffed — see `always_redraw` — but doing that every frame meant an
/// idle frame emitted 2.7 kB and a keystroke in the editor nearly 2.8 kB,
/// almost all of it a grid nobody had touched. Each pane is now re-sent
/// only when its own appearance changed.
#[test]
fn a_keystroke_does_not_redraw_the_results_pane() {
    let r = QueryResult {
        columns: (0..12)
            .map(|i| (format!("col_{i}"), "String".into()))
            .collect(),
        rows: (0..2000)
            .map(|n| (0..12).map(|c| format!("v_{n}_{c}")).collect())
            .collect(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Editor, EditorMode::Insert, r);
    let tap = Tap::default();
    let mut t = recording_terminal(&tap);

    // the opening frame forces both panes; the keystroke after it pays once
    // to unmark them, which is the same cost as drawing them at all
    t.draw(|f| draw::draw(f, &mut a)).expect("open");
    for _ in 0..2 {
        let k = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        a.events.on_key_event(k, a.content.editor());
        t.draw(|f| draw::draw(f, &mut a)).expect("warm");
    }
    let _ = tap.take();

    let k = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
    a.events.on_key_event(k, a.content.editor());
    t.draw(|f| draw::draw(f, &mut a)).expect("keystroke");
    let typing = tap.take();

    t.draw(|f| draw::draw(f, &mut a)).expect("idle");
    let idle = tap.take();

    assert!(
        typing < 600,
        "a keystroke emitted {typing} bytes; the results pane is being re-sent"
    );
    assert!(idle < 100, "an unchanged frame emitted {idle} bytes");
}
/// ...but a pane that did change is still re-sent whole, or the trailing
/// half of a replaced wide glyph stays on screen.
#[test]
fn a_changed_pane_is_still_re_sent() {
    let r = QueryResult {
        columns: vec![("c".into(), "String".into())],
        rows: (0..200).map(|i| vec![format!("row {i}")]).collect(),
        ..Default::default()
    };
    let mut a = app_with(Focus::Results, EditorMode::Normal, r);
    let tap = Tap::default();
    let mut t = recording_terminal(&tap);
    for _ in 0..3 {
        t.draw(|f| draw::draw(f, &mut a)).expect("warm");
    }
    let _ = tap.take();

    a.select_row(a.row + 1);
    t.draw(|f| draw::draw(f, &mut a)).expect("moved");
    assert!(
        tap.take() > 200,
        "moving the cursor did not re-send the pane, so a wide glyph could linger"
    );
}

//! Rendering tests against ratatui's `TestBackend`.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

use hem_core::Source;
use hem_tui::app::App;
use hem_tui::config::Config;
use hem_tui::keymap::Action;
use hem_tui::modal::Modal;
use hem_tui::{ui, RunOptions};

const SAMPLE: &str = "\
2026-10-13 10:02:11.204 INFO  server started on :8080
2026-10-13 10:02:14.880 WARN  slow query (812ms)
2026-10-13 10:02:15.001 ERROR connection reset by peer
2026-10-13 10:02:15.002 ERROR connection reset by peer
2026-10-13 10:02:15.003 ERROR connection reset by peer
2026-10-13 10:02:16.100 INFO  user bob logged in from 10.0.0.12
2026-10-13 10:02:17.300 DEBUG cache miss key=orders:42
2026-10-13 10:02:19.700 FATAL disk quota exceeded
2026-10-13 10:02:20.900 INFO  request completed status=200
";

fn app_with(text: &str, collapse: bool) -> App {
    let src = Source::from_bytes("app.log", text.as_bytes().to_vec());
    let opts = RunOptions {
        sources: vec![src],
        merge: false,
        config: Config::default(),
        config_path: None,
        ascii: false,
        mouse: true,
        theme: None,
        initial_filter: Default::default(),
        follow: false,
        collapse: Some(collapse),
        debug_log: None,
        session_name: None,
        session: None,
    };
    let app = App::new(opts).expect("app");
    wait_view(&app);
    app
}

fn wait_view(app: &App) {
    assert!(hem_core::view::wait_complete(
        &app.tab().view,
        Duration::from_secs(5)
    ));
}

fn render(app: &mut App, w: u16, h: u16) -> Vec<String> {
    let backend = TestBackend::new(w, h);
    let mut term = Terminal::new(backend).expect("terminal");
    term.draw(|f| ui::render(app, f)).expect("draw");
    let buf = term.backend().buffer().clone();
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| {
                    buf.cell((x, y))
                        .map(|c| c.symbol().to_string())
                        .unwrap_or_default()
                })
                .collect::<String>()
        })
        .collect()
}

fn key(app: &mut App, c: char) {
    app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
}

fn key_code(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn type_text(app: &mut App, s: &str) {
    for c in s.chars() {
        key(app, c);
    }
}

fn joined(lines: &[String]) -> String {
    lines.join("\n")
}

#[test]
fn main_view_renders_title_lines_and_status() {
    let mut app = app_with(SAMPLE, false);
    let lines = render(&mut app, 100, 20);
    assert!(lines[0].contains("hem"), "{}", lines[0]);
    assert!(lines[0].contains("app.log"), "{}", lines[0]);
    assert!(lines[0].contains("9 lines"), "{}", lines[0]);
    let body = joined(&lines);
    assert!(body.contains("server started on :8080"), "{body}");
    assert!(body.contains("disk quota exceeded"), "{body}");
    let status = &lines[19];
    assert!(status.contains("line 1"), "{status}");
    assert!(status.contains("help"), "{status}");
    assert!(status.contains("4 errors"), "{status}");
}

#[test]
fn scrolling_moves_cursor_and_status() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, 'j');
    key(&mut app, 'j');
    assert_eq!(app.tab().cursor, 2);
    let lines = render(&mut app, 100, 20);
    assert!(lines[19].contains("line 3"), "{}", lines[19]);
    key(&mut app, 'G');
    assert_eq!(app.tab().cursor, 8);
    key(&mut app, 'g');
    assert_eq!(app.tab().cursor, 0);
    key_code(&mut app, KeyCode::PageDown);
    assert_eq!(app.tab().cursor, 8);
}

#[test]
fn collapse_shows_count_badge() {
    let mut app = app_with(SAMPLE, true);
    let lines = render(&mut app, 100, 20);
    let body = joined(&lines);
    assert!(body.contains("×3"), "{body}");
    assert_eq!(app.tab().len(), 7);
    // Expanding the run shows the members.
    key(&mut app, 'j');
    key(&mut app, 'j');
    key(&mut app, 'x');
    let lines = render(&mut app, 100, 20);
    let n = lines
        .iter()
        .filter(|l| l.contains("connection reset by peer"))
        .count();
    assert_eq!(n, 3, "{}", joined(&lines));
}

#[test]
fn search_prompt_and_matches() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, '/');
    let lines = render(&mut app, 100, 20);
    assert!(
        joined(&lines).contains("regex (smart case)"),
        "{}",
        joined(&lines)
    );
    type_text(&mut app, "reset");
    key_code(&mut app, KeyCode::Enter);
    let search = app.tab().search.clone().expect("search started");
    assert!(hem_core::search::wait_complete(
        &search,
        Duration::from_secs(5)
    ));
    assert_eq!(search.count(), 3);
    // Submitting jumps to the first match (once the search has found it).
    app.tick();
    assert_eq!(app.tab().cursor, 2);
    key(&mut app, 'n');
    assert_eq!(app.tab().cursor, 3);
    key(&mut app, 'n');
    assert_eq!(app.tab().cursor, 4);
    key(&mut app, 'N');
    assert_eq!(app.tab().cursor, 3);
    let lines = render(&mut app, 100, 20);
    let body = joined(&lines);
    assert!(body.contains("/reset"), "chip missing: {body}");
    assert!(body.contains("3 matches"), "{body}");
}

#[test]
fn submitting_a_search_jumps_to_the_first_match() {
    // The jump used to be tried before the background search had any
    // results, so it always said "no matches" and stayed put.
    let mut app = app_with(SAMPLE, false);
    type_text(&mut app, "/reset");
    key_code(&mut app, KeyCode::Enter);
    let search = app.tab().search.clone().expect("search started");
    assert!(hem_core::search::wait_complete(
        &search,
        Duration::from_secs(5)
    ));
    app.tick();
    assert_eq!(app.tab().cursor, 2, "first match after the cursor");
    let lines = render(&mut app, 100, 20);
    assert!(joined(&lines).contains("match 1/3"), "{}", joined(&lines));

    // Any other key in the meantime cancels the jump.
    let mut app = app_with(SAMPLE, false);
    type_text(&mut app, "/reset");
    key_code(&mut app, KeyCode::Enter);
    key(&mut app, 'G');
    let search = app.tab().search.clone().expect("search started");
    assert!(hem_core::search::wait_complete(
        &search,
        Duration::from_secs(5)
    ));
    let bottom = app.tab().cursor;
    app.tick();
    assert_eq!(app.tab().cursor, bottom);
}

#[test]
fn level_cycle_adds_chip_and_filters() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, 'l'); // debug
    key(&mut app, 'l'); // info
    key(&mut app, 'l'); // warn
    wait_view(&app);
    let lines = render(&mut app, 100, 20);
    let body = joined(&lines);
    assert!(body.contains("level ≥ WARN"), "{body}");
    assert_eq!(app.tab().len(), 5);
    assert!(!body.contains("cache miss"), "{body}");
    // Clicking the chip's area removes it.
    let chip_hit = app
        .hits
        .iter()
        .find(|(_, h)| matches!(h, hem_tui::app::Hit::Chip(0)))
        .map(|(r, _)| *r)
        .expect("chip hit region");
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: chip_hit.x + 1,
        row: chip_hit.y,
        modifiers: KeyModifiers::NONE,
    });
    wait_view(&app);
    assert_eq!(app.tab().len(), 9);
}

#[test]
fn include_filter_prompt() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, '&');
    type_text(&mut app, "logged in");
    key_code(&mut app, KeyCode::Enter);
    wait_view(&app);
    assert_eq!(app.tab().len(), 1);
    key(&mut app, 'X');
    wait_view(&app);
    assert_eq!(app.tab().len(), 9);
}

#[test]
fn next_error_jumps() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, 'e');
    assert_eq!(app.tab().cursor, 2);
    key(&mut app, 'e');
    assert_eq!(app.tab().cursor, 3);
    key(&mut app, 'G');
    key(&mut app, 'E');
    assert_eq!(app.tab().cursor, 7);
}

#[test]
fn help_modal_lists_keys() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, '?');
    let lines = render(&mut app, 100, 40);
    let body = joined(&lines);
    assert!(body.contains("Help"), "{body}");
    assert!(body.contains("Navigation"), "{body}");
    assert!(body.contains("Next error"), "{body}");
    key_code(&mut app, KeyCode::Esc);
    assert!(app.modal.is_none());
}

#[test]
fn palette_filters_and_runs_actions() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, ':');
    type_text(&mut app, "wrap");
    let lines = render(&mut app, 100, 30);
    let body = joined(&lines);
    assert!(body.contains("Command palette"), "{body}");
    assert!(body.contains("Toggle line wrap"), "{body}");
    assert!(!app.tab().wrap);
    key_code(&mut app, KeyCode::Enter);
    assert!(app.tab().wrap);
    assert!(app.modal.is_none());
}

#[test]
fn templates_view_renders_table() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, 't');
    let c = app.tab().clusters.clone().expect("clusters");
    assert!(hem_core::cluster::wait_complete(&c, Duration::from_secs(5)));
    let lines = render(&mut app, 120, 20);
    let body = joined(&lines);
    assert!(body.contains("count"), "{body}");
    assert!(body.contains("template"), "{body}");
    assert!(body.contains("connection reset by peer"), "{body}");
    // Enter applies the selected template as a filter.
    key_code(&mut app, KeyCode::Enter);
    assert!(!app.templates_mode);
    assert!(app.tab().filter.template.is_some());
    wait_view(&app);
    assert!(!app.tab().is_empty() && app.tab().len() < 9);
}

#[test]
fn detail_modal_shows_context() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, 'j');
    key_code(&mut app, KeyCode::Enter);
    let lines = render(&mut app, 100, 30);
    let body = joined(&lines);
    assert!(body.contains("Line 2"), "{body}");
    assert!(body.contains("WARN"), "{body}");
    assert!(body.contains("Context"), "{body}");
}

#[test]
fn mouse_click_selects_row_and_minimap_jumps() {
    let mut app = app_with(SAMPLE, false);
    let _ = render(&mut app, 100, 20);
    let row_hit = app
        .hits
        .iter()
        .find(|(_, h)| matches!(h, hem_tui::app::Hit::Row(4)))
        .map(|(r, _)| *r)
        .expect("row hit");
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: row_hit.x + 5,
        row: row_hit.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.tab().cursor, 4);
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.tab().cursor, 7);
}

#[test]
fn goto_line_percent_and_time() {
    let mut app = app_with(SAMPLE, false);
    app.goto("5");
    assert_eq!(app.tab().cursor, 4);
    app.goto("100%");
    assert_eq!(app.tab().cursor, 8);
    app.goto("2026-10-13T10:02:16Z");
    assert_eq!(app.tab().cursor, 5);
}

#[test]
fn tiny_terminal_does_not_panic() {
    let mut app = app_with(SAMPLE, true);
    let _ = render(&mut app, 8, 2);
    let _ = render(&mut app, 20, 3);
    key(&mut app, '?');
    let _ = render(&mut app, 20, 5);
}

#[test]
fn ascii_mode_renders_without_box_drawing() {
    let src = Source::from_bytes("a.log", SAMPLE.as_bytes().to_vec());
    let opts = RunOptions {
        sources: vec![src],
        merge: false,
        config: Config::default(),
        config_path: None,
        ascii: true,
        mouse: true,
        theme: Some("light".into()),
        initial_filter: Default::default(),
        follow: false,
        collapse: Some(true),
        debug_log: None,
        session_name: None,
        session: None,
    };
    let mut app = App::new(opts).unwrap();
    wait_view(&app);
    key(&mut app, '?');
    let lines = render(&mut app, 100, 30);
    let body = joined(&lines);
    assert!(!body.contains('╭') && !body.contains('─'), "{body}");
    assert!(body.contains('+'), "{body}");
}

#[test]
fn follow_sticks_to_bottom_as_source_grows() {
    let src = Source::from_bytes("grow.log", b"one\ntwo\n".to_vec());
    let opts = RunOptions {
        sources: vec![src.clone()],
        merge: false,
        config: Config::default(),
        config_path: None,
        ascii: false,
        mouse: true,
        theme: None,
        initial_filter: Default::default(),
        follow: true,
        collapse: Some(false),
        debug_log: None,
        session_name: None,
        session: None,
    };
    let mut app = App::new(opts).unwrap();
    wait_view(&app);
    let _ = render(&mut app, 60, 10);
    src.append_bytes(b"three\nfour\n");
    let start = Instant::now();
    while app.tab().len() < 4 && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    app.tick();
    assert_eq!(app.tab().cursor, 3);
    let lines = render(&mut app, 60, 10);
    assert!(lines[0].contains("following"), "{}", lines[0]);
}

/// A long log with one distinctive line near the top.
fn long_log() -> String {
    let mut s = String::from("2026-10-13 10:00:00.000 ERROR the line worth keeping\n");
    for i in 1..200 {
        s.push_str(&format!(
            "2026-10-13 10:{:02}:{:02}.000 INFO  routine line {i}\n",
            i / 60,
            i % 60
        ));
    }
    s
}

#[test]
fn pinned_lines_stay_on_screen_and_are_jumpable() {
    let mut app = app_with(&long_log(), false);
    key(&mut app, 'p');
    app.tick();
    key(&mut app, 'G');
    let lines = render(&mut app, 100, 30);
    let body = joined(&lines);
    // Scrolled to the bottom, the pinned line is still shown in the strip.
    assert!(body.contains("the line worth keeping"), "{body}");
    assert!(body.contains("1 pinned"), "{body}");
    assert!(body.contains("routine line 199"), "{body}");
    // ']' wraps around to the pin.
    key(&mut app, ']');
    assert_eq!(app.tab().cursor, 0);
    // Clicking the pin in the strip jumps there too.
    key(&mut app, 'G');
    let _ = render(&mut app, 100, 30);
    let pin_hit = app
        .hits
        .iter()
        .find(|(_, h)| matches!(h, hem_tui::app::Hit::Pin(0)))
        .map(|(r, _)| *r)
        .expect("pin hit");
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: pin_hit.x + 5,
        row: pin_hit.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.tab().cursor, 0);
    // The minimap marks the pin.
    let lines = render(&mut app, 100, 30);
    assert!(joined(&lines).contains('◆'));
}

#[test]
fn pins_hidden_by_filters_are_reported() {
    let mut app = app_with(&long_log(), false);
    key(&mut app, 'j');
    key(&mut app, 'p'); // pin "routine line 1"
    key(&mut app, 'l');
    key(&mut app, 'l');
    key(&mut app, 'l');
    key(&mut app, 'l'); // level >= error
    wait_view(&app);
    app.tick();
    let lines = render(&mut app, 100, 30);
    let body = joined(&lines);
    assert!(body.contains("filtered out"), "{body}");
    assert!(body.contains("routine line 1"), "{body}");
}

fn json_log() -> String {
    let mut s = String::new();
    for i in 0..60 {
        let extra = if i % 2 == 0 { ",\"user\":\"bob\"" } else { "" };
        s.push_str(&format!(
            "{{\"time\":\"2026-10-13T10:00:{:02}Z\",\"level\":\"info\",\"status\":{},\"msg\":\"request {i}\"{extra}}}\n",
            i,
            200 + i % 3
        ));
    }
    s
}

#[test]
fn field_columns_have_a_stable_header() {
    let mut app = app_with(&json_log(), false);
    key(&mut app, 'C');
    let lines = render(&mut app, 120, 20);
    let header = lines
        .iter()
        .find(|l| l.contains("status") && l.contains("msg"))
        .cloned()
        .expect("header");
    let col = |l: &str, needle: &str| l.find(needle);
    // Values sit under their header.
    let row = lines
        .iter()
        .find(|l| l.contains("request 0 "))
        .cloned()
        .expect("row");
    assert_eq!(
        col(&header, "msg"),
        col(&row, "request 0"),
        "{header}\n{row}"
    );
    // Scrolling does not change the columns.
    let before = app.tab().col_layout.clone();
    for _ in 0..30 {
        key(&mut app, 'j');
    }
    let lines = render(&mut app, 120, 20);
    assert_eq!(app.tab().col_layout, before);
    // Compare the log column only (the scrollbar moves).
    let log = |l: &str| l.chars().take(100).collect::<String>();
    assert!(
        lines.iter().any(|l| log(l) == log(&header)),
        "{}",
        joined(&lines)
    );
    assert!(header.find("time") < header.find("level"), "{header}");
}

#[test]
fn many_sources_merge_lazily_and_keep_the_active_tab_visible() {
    let sources: Vec<Source> = (0..300)
        .map(|i| {
            Source::from_bytes(
                format!("svc{i}.log"),
                format!("2026-10-13 10:00:{:02}.000 INFO  hello from {i}\n", i % 60).into_bytes(),
            )
        })
        .collect();
    let opts = RunOptions {
        sources,
        merge: true,
        config: Config::default(),
        config_path: None,
        ascii: false,
        mouse: true,
        theme: None,
        initial_filter: Default::default(),
        follow: false,
        collapse: Some(false),
        debug_log: None,
        session_name: None,
        session: None,
    };
    let mut app = App::new(opts).expect("app");
    wait_view(&app);
    assert_eq!(app.tab().name, "merged");
    assert_eq!(app.tab().len(), 300);
    // Per-file views are not built until their tab is shown.
    assert!(app.tabs[..300].iter().all(|t| !t.view.is_started()));
    let lines = render(&mut app, 120, 20);
    let tabs = &lines[1];
    assert!(tabs.contains("merged"), "{tabs}");
    assert!(tabs.contains("more"), "{tabs}");
    // Switching tabs builds that tab's view and keeps it in sight.
    key_code(&mut app, KeyCode::BackTab);
    app.tick();
    assert!(app.tab().view.is_started());
    let lines = render(&mut app, 120, 20);
    assert!(lines[1].contains("svc299.log"), "{}", lines[1]);
}

#[test]
fn source_picker_scrolls_to_the_selection() {
    let sources: Vec<Source> = (0..100)
        .map(|i| Source::from_bytes(format!("svc{i}.log"), b"x\n".to_vec()))
        .collect();
    let opts = RunOptions {
        sources,
        merge: true,
        config: Config::default(),
        config_path: None,
        ascii: false,
        mouse: true,
        theme: None,
        initial_filter: Default::default(),
        follow: false,
        collapse: Some(false),
        debug_log: None,
        session_name: None,
        session: None,
    };
    let mut app = App::new(opts).expect("app");
    key(&mut app, 'S');
    let body = joined(&render(&mut app, 100, 24));
    // The merged tab (last) is selected and scrolled into view.
    assert!(body.contains("merged · 100 sources"), "{body}");
    assert!(body.contains("svc99.log                  2 B"), "{body}");
}

#[test]
fn source_picker_filters_as_you_type() {
    let sources: Vec<Source> = (0..120)
        .map(|i| {
            let svc = if i % 2 == 0 { "api" } else { "worker" };
            Source::from_bytes(format!("{svc}-{i}.log"), b"x\n".to_vec())
        })
        .collect();
    let opts = RunOptions {
        sources,
        merge: false,
        config: Config::default(),
        config_path: None,
        ascii: false,
        mouse: true,
        theme: None,
        initial_filter: Default::default(),
        follow: false,
        collapse: Some(false),
        debug_log: None,
        session_name: None,
        session: None,
    };
    let mut app = App::new(opts).expect("app");
    key(&mut app, 'S');
    // Letters type into the filter instead of acting as keys ('q', 'j').
    type_text(&mut app, "WORKER -7");
    let body = joined(&render(&mut app, 100, 30));
    assert!(body.contains("6 of 120"), "{body}");
    assert!(body.contains("worker-7.log"), "{body}");
    assert!(body.contains("worker-79.log"), "{body}");
    assert!(!body.contains("worker-17.log"), "{body}");
    assert!(
        !body
            .lines()
            .any(|l| l.contains("api-") && l.contains("· plain")),
        "{body}"
    );
    assert!(app.modal.is_some());
    // Down then Enter switches to the second match.
    key_code(&mut app, KeyCode::Down);
    key_code(&mut app, KeyCode::Enter);
    assert!(app.modal.is_none());
    assert_eq!(app.tab().name, "worker-71.log");

    // Esc clears a filter before it closes the picker.
    key(&mut app, 'S');
    type_text(&mut app, "nothing-like-this");
    let body = joined(&render(&mut app, 100, 30));
    assert!(body.contains("no open source matches"), "{body}");
    key_code(&mut app, KeyCode::Esc);
    assert!(app.modal.is_some());
    let body = joined(&render(&mut app, 100, 30));
    assert!(body.contains("120 open"), "{body}");
    key_code(&mut app, KeyCode::Esc);
    assert!(app.modal.is_none());

    // Ctrl+D closes the selected source.
    key(&mut app, 'S');
    type_text(&mut app, "api-0.");
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert_eq!(app.tabs.len(), 119);
    assert!(app.tabs.iter().all(|t| t.name != "api-0.log"));
}

// --- Regression tests for the TUI review fixes --------------------------

fn app_from(
    sources: Vec<Source>,
    config: Config,
    collapse: bool,
    follow: bool,
    filter: hem_core::filter::FilterSpec,
) -> App {
    let opts = RunOptions {
        sources,
        merge: false,
        config,
        config_path: None,
        ascii: false,
        mouse: true,
        theme: None,
        initial_filter: filter,
        follow,
        collapse: Some(collapse),
        debug_log: None,
        session_name: None,
        session: None,
    };
    let app = App::new(opts).expect("app");
    wait_view(&app);
    app
}

/// Render and also return where the terminal cursor was left.
fn render_with_cursor(app: &mut App, w: u16, h: u16) -> (Vec<String>, (u16, u16)) {
    let backend = TestBackend::new(w, h);
    let mut term = Terminal::new(backend).expect("terminal");
    term.draw(|f| ui::render(app, f)).expect("draw");
    let pos = term.get_cursor_position().expect("cursor");
    let buf = term.backend().buffer().clone();
    let lines = (0..h)
        .map(|y| {
            (0..w)
                .map(|x| {
                    buf.cell((x, y))
                        .map(|c| c.symbol().to_string())
                        .unwrap_or_default()
                })
                .collect::<String>()
        })
        .collect();
    (lines, (pos.x, pos.y))
}

fn click(app: &mut App, x: u16, y: u16) {
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    });
}

fn hit_rect(app: &App, want: impl Fn(&hem_tui::app::Hit) -> bool) -> ratatui::layout::Rect {
    app.hits
        .iter()
        .find(|(_, h)| want(h))
        .map(|(r, _)| *r)
        .expect("hit region")
}

/// Tick until the rebuilt view is complete and the cursor has been placed.
fn settle(app: &mut App) {
    let start = Instant::now();
    loop {
        app.tick();
        if app.tab().view.is_complete() && app.tab().pending_anchor.is_none() {
            app.tick();
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "never settled");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Lines far wider than the test terminals, each with an end marker.
fn wide_log(n: usize) -> String {
    let mut s = String::new();
    for i in 0..n {
        s.push_str(&format!(
            "2026-10-13 10:{:02}:{:02}.000 INFO  request {i} handled by a worker with a message \
             long enough to wrap over several terminal lines when the pane is sixty columns \
             wide, end=ROW{i}END\n",
            (i / 60) % 60,
            i % 60
        ));
    }
    s
}

fn cursor_row_drawn(app: &App) -> bool {
    let t = app.tab();
    t.last_visible.iter().any(|(r, _, _)| *r == t.cursor)
}

#[test]
fn wrapped_rows_keep_the_cursor_and_the_last_line_on_screen() {
    // Scrolling used to count one terminal line per row, so with wrapping
    // the cursor walked off the bottom and `G` did not show the last line.
    let mut app = app_with(&wide_log(200), false);
    let _ = render(&mut app, 60, 24);
    key(&mut app, 'w');
    let _ = render(&mut app, 60, 24);
    for i in 1..=40 {
        key(&mut app, 'j');
        let lines = render(&mut app, 60, 24);
        assert!(cursor_row_drawn(&app), "cursor off screen after {i} rows");
        assert!(
            joined(&lines).contains(&format!("ROW{i}END")),
            "row {i} cut off:\n{}",
            joined(&lines)
        );
    }
    key(&mut app, 'G');
    let lines = render(&mut app, 60, 24);
    assert_eq!(app.tab().cursor, 199);
    assert!(joined(&lines).contains("ROW199END"), "{}", joined(&lines));
    // A page is what was on screen, not the pane height in rows.
    key(&mut app, 'g');
    let _ = render(&mut app, 60, 24);
    let shown = app.tab().last_visible.len();
    key_code(&mut app, KeyCode::PageDown);
    assert_eq!(app.tab().cursor, shown);
}

#[test]
fn follow_with_wrapping_shows_the_newest_line() {
    let src = Source::from_bytes("grow.log", wide_log(100).into_bytes());
    let mut config = Config::default();
    config.defaults.wrap = true;
    let mut app = app_from(vec![src.clone()], config, false, true, Default::default());
    let _ = render(&mut app, 60, 24);
    app.tick();
    src.append_bytes(b"2026-10-13 11:00:00.000 INFO  the newest line\n");
    let start = Instant::now();
    while app.tab().len() < 101 && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    app.tick();
    let lines = render(&mut app, 60, 24);
    assert_eq!(app.tab().cursor, 100);
    assert!(
        joined(&lines).contains("the newest line"),
        "{}",
        joined(&lines)
    );
}

#[test]
fn expanded_run_keeps_the_cursor_on_screen_and_says_what_is_left() {
    let mut s = String::new();
    for i in 0..600 {
        s.push_str(&format!(
            "2026-10-13 10:{:02}:{:02}.000 ERROR connection reset by peer\n",
            (i / 60) % 60,
            i % 60
        ));
    }
    for i in 0..50 {
        let word = ["alpha", "beta gamma", "delta epsilon zeta", "eta"][i % 4];
        s.push_str(&format!("2026-10-13 11:00:{i:02}.000 INFO  {word}\n"));
    }
    let mut app = app_with(&s, true);
    let _ = render(&mut app, 100, 24);
    assert_eq!(app.tab().view.row(0).map(|r| r.count()), Some(600));
    key(&mut app, 'x');
    let _ = render(&mut app, 100, 24);
    // The expanded run fills the pane; moving on must scroll past it.
    key(&mut app, 'j');
    let _ = render(&mut app, 100, 24);
    assert_eq!(app.tab().cursor, 1);
    assert!(cursor_row_drawn(&app));
    // Only the first 500 lines of a run are listed; the rest is announced.
    key(&mut app, 'k');
    let lines = render(&mut app, 100, 520);
    assert!(joined(&lines).contains("100 more"), "hint missing");
}

#[test]
fn clicks_do_not_reach_through_a_modal() {
    let sources = vec![
        Source::from_bytes("a.log", SAMPLE.as_bytes().to_vec()),
        Source::from_bytes("b.log", SAMPLE.as_bytes().to_vec()),
    ];
    let mut app = app_from(sources, Config::default(), false, false, Default::default());
    key(&mut app, 'l');
    wait_view(&app);
    let _ = render(&mut app, 80, 24);
    let tab = hit_rect(&app, |h| matches!(h, hem_tui::app::Hit::Tab(1)));
    let chip = hit_rect(&app, |h| matches!(h, hem_tui::app::Hit::Chip(0)));
    // Help covers the whole 80x24 screen, tab bar and filter bar included.
    key(&mut app, '?');
    let _ = render(&mut app, 80, 24);
    click(&mut app, tab.x + 1, tab.y);
    assert_eq!(app.active, 0, "the click switched tabs under the modal");
    assert!(app.modal.is_some());
    click(&mut app, chip.x + 1, chip.y);
    assert!(app.tab().filter.min_level.is_some(), "chip removed");
    assert!(app.modal.is_some());

    // A click outside the box closes the modal and does nothing else.
    let mut app = app_with(SAMPLE, false);
    key(&mut app, ',');
    let _ = render(&mut app, 120, 40);
    let row = hit_rect(&app, |h| matches!(h, hem_tui::app::Hit::Row(3)));
    click(&mut app, row.x + 1, row.y);
    assert!(app.modal.is_none());
    assert_eq!(app.tab().cursor, 0);
    // Items inside the box still work.
    key(&mut app, ',');
    let _ = render(&mut app, 120, 40);
    let item = hit_rect(&app, |h| matches!(h, hem_tui::app::Hit::ModalItem(3)));
    let wrap = app.tab().wrap;
    click(&mut app, item.x + 1, item.y);
    assert_ne!(app.tab().wrap, wrap);
    assert!(app.modal.is_some());
}

/// 2000 lines, an "ERROR timeout" every hundred.
fn sparse_errors() -> String {
    let mut s = String::new();
    for i in 0..2000 {
        let what = if i % 100 == 7 {
            "ERROR timeout"
        } else {
            "INFO  ok"
        };
        s.push_str(&format!(
            "2026-10-13 10:{:02}:{:02}.000 {what} line {i}\n",
            (i / 60) % 60,
            i % 60
        ));
    }
    s
}

#[test]
fn a_filter_fixed_after_matching_nothing_does_not_strand_the_cursor() {
    // An empty view has no row to anchor on.  The cursor used to keep its
    // old index, far past the end of the next (shorter) view, which then
    // drew a single row and nothing else.
    let mut app = app_with(&sparse_errors(), false);
    let _ = render(&mut app, 100, 30);
    app.goto("1990");
    let _ = render(&mut app, 100, 30);
    type_text(&mut app, "&tiemout");
    key_code(&mut app, KeyCode::Enter);
    settle(&mut app);
    assert_eq!(app.tab().len(), 0);
    let _ = render(&mut app, 100, 30);
    // Fix the typo in the filter editor.
    key(&mut app, 'F');
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_text(&mut app, "timeout");
    key_code(&mut app, KeyCode::Enter);
    settle(&mut app);
    assert_eq!(app.tab().len(), 20);
    let lines = render(&mut app, 100, 30);
    let body = joined(&lines);
    // Back near where it was: the last match, with its neighbours above.
    assert_eq!(app.tab().cursor, 19);
    assert!(cursor_row_drawn(&app));
    assert!(body.contains("line 1907"), "{body}");
    assert!(body.contains("line 1807"), "{body}");
    assert!(lines[29].contains("line 1,908"), "{}", lines[29]);
}

#[test]
fn closing_a_tab_before_the_active_one_keeps_the_active_tab() {
    let sources = ["a.log", "b.log", "c.log", "d.log"]
        .iter()
        .map(|n| Source::from_bytes(*n, SAMPLE.as_bytes().to_vec()))
        .collect();
    let mut app = app_from(sources, Config::default(), false, false, Default::default());
    key_code(&mut app, KeyCode::Tab);
    assert_eq!(app.tab().name, "b.log");
    key(&mut app, 'S');
    key_code(&mut app, KeyCode::Up);
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    key_code(&mut app, KeyCode::Esc);
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.tab().name, "b.log");
}

#[test]
fn filter_editor_enter_on_the_level_row_applies() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, 'F');
    for _ in 0..3 {
        key_code(&mut app, KeyCode::Tab);
    }
    for _ in 0..4 {
        key_code(&mut app, KeyCode::Right); // trace, debug, info, warn
    }
    key_code(&mut app, KeyCode::Enter);
    assert!(app.modal.is_none(), "Enter changed the level instead");
    assert_eq!(app.tab().filter.min_level, Some(hem_core::Level::Warn));
}

#[test]
fn detail_star_works_on_a_structured_line_in_a_plain_source() {
    let text = "\
2026-10-13 10:02:11.204 INFO  server started on :8080
2026-10-13 10:02:14.880 WARN  slow query (812ms)
{\"time\":\"2026-10-13T10:02:15Z\",\"level\":\"error\",\"msg\":\"boom\",\"request_id\":\"abc123\"}
2026-10-13 10:02:16.100 INFO  user bob logged in from 10.0.0.12
2026-10-13 10:02:17.300 DEBUG cache miss key=orders:42
2026-10-13 10:02:19.700 FATAL disk quota exceeded
";
    let mut app = app_with(text, false);
    key(&mut app, 'j');
    key(&mut app, 'j');
    key_code(&mut app, KeyCode::Enter);
    let body = joined(&render(&mut app, 100, 30));
    assert!(body.contains("request_id"), "{body}");
    // Tab stops at the last field instead of running past it.
    for _ in 0..10 {
        key_code(&mut app, KeyCode::Tab);
    }
    let fields = match &app.modal {
        Some(hem_tui::modal::Modal::Detail {
            row,
            selected_field,
            ..
        }) => {
            let fields = app.detail_fields(*row);
            assert_eq!(*selected_field, fields.len() - 1);
            fields
        }
        other => panic!("detail modal expected, got {other:?}"),
    };
    key(&mut app, '*');
    let want = &fields.last().expect("fields").1;
    assert_eq!(
        app.tab().highlight.as_ref().map(|m| m.text.as_str()),
        Some(want.as_str())
    );
}

#[test]
fn prompt_patterns_are_read_like_the_filter_editor_reads_them() {
    let text = "alpha a.b one\nbeta axb two\nalpha a.b x123y\nalpha a.b x.*y literal\n";
    // With "literal" on, a pattern typed at the prompt is literal too, so
    // the filter editor and a saved session rebuild the same filter.
    let spec = hem_core::filter::FilterSpec {
        include: vec!["a.b".into()],
        literal: true,
        ..Default::default()
    };
    let src = Source::from_bytes("app.log", text.as_bytes().to_vec());
    let mut app = app_from(vec![src], Config::default(), false, false, spec);
    assert_eq!(app.tab().len(), 3);
    type_text(&mut app, "&x.*y");
    key_code(&mut app, KeyCode::Enter);
    settle(&mut app);
    assert_eq!(app.tab().len(), 1);
    key(&mut app, 'F');
    key_code(&mut app, KeyCode::Enter);
    settle(&mut app);
    assert_eq!(app.tab().len(), 1, "apply without edits changed the filter");

    // `&&` separates entries at the prompt as it does in the editor.
    let mut app = app_with("if x && y then\nonly x\nonly y\nx and y\n", false);
    type_text(&mut app, "&x && y");
    key_code(&mut app, KeyCode::Enter);
    settle(&mut app);
    assert_eq!(app.tab().filter.spec.include, vec!["x", "y"]);
    assert_eq!(app.tab().len(), 3);
    key(&mut app, 'F');
    key_code(&mut app, KeyCode::Enter);
    settle(&mut app);
    assert_eq!(app.tab().len(), 3);
}

#[test]
fn pins_are_reported_hidden_when_nothing_matches() {
    let mut app = app_with(&long_log(), false);
    key(&mut app, 'j');
    key(&mut app, 'p');
    type_text(&mut app, "&zzzzzz");
    key_code(&mut app, KeyCode::Enter);
    settle(&mut app);
    assert_eq!(app.tab().len(), 0);
    let body = joined(&render(&mut app, 100, 30));
    assert!(body.contains("filtered out"), "{body}");
    app.notices.clear();
    key(&mut app, ']');
    let notice = app
        .notices
        .back()
        .map(|n| n.text.clone())
        .unwrap_or_default();
    assert!(notice.contains("hidden by the current filters"), "{notice}");
}

#[test]
fn scrolling_past_the_end_does_not_have_to_be_undone() {
    // Help.
    let mut app = app_with(SAMPLE, false);
    key(&mut app, '?');
    for _ in 0..300 {
        key(&mut app, 'j');
    }
    let bottom = render(&mut app, 80, 24);
    key(&mut app, 'k');
    let up_one = render(&mut app, 80, 24);
    assert_ne!(bottom, up_one, "one step up from the end did nothing");

    // Detail.
    let mut app = app_with(&long_log(), false);
    key_code(&mut app, KeyCode::Enter);
    for _ in 0..50 {
        key_code(&mut app, KeyCode::PageDown);
    }
    let _ = render(&mut app, 80, 12);
    match &app.modal {
        Some(hem_tui::modal::Modal::Detail { scroll, .. }) => assert!(*scroll < 30, "{scroll}"),
        other => panic!("detail modal expected, got {other:?}"),
    }

    // Sideways: stops where the longest line on screen ends.
    let mut app = app_with(&wide_log(20), false);
    let _ = render(&mut app, 60, 24);
    for _ in 0..200 {
        key_code(&mut app, KeyCode::Right);
        let _ = render(&mut app, 60, 24);
    }
    let lines = render(&mut app, 60, 24);
    assert!(app.tab().hscroll < 300, "{}", app.tab().hscroll);
    assert!(joined(&lines).contains("ROW0END"), "{}", joined(&lines));
    // Lines that fit do not scroll at all.
    let mut app = app_with(SAMPLE, false);
    let _ = render(&mut app, 100, 20);
    key_code(&mut app, KeyCode::Right);
    assert_eq!(app.tab().hscroll, 0);
}

#[test]
fn palette_cursor_follows_the_input_cursor() {
    let mut app = app_with(SAMPLE, false);
    key(&mut app, ':');
    type_text(&mut app, "wrap");
    let (_, end) = render_with_cursor(&mut app, 100, 30);
    key_code(&mut app, KeyCode::Left);
    key_code(&mut app, KeyCode::Left);
    let (_, moved) = render_with_cursor(&mut app, 100, 30);
    assert_eq!((moved.0 + 2, moved.1), end);
}

#[test]
fn status_bar_hints_are_clickable_over_their_whole_text() {
    let mut app = app_with(SAMPLE, false);
    let lines = render(&mut app, 100, 20);
    let status: Vec<char> = lines[19].chars().collect();
    let find = |needle: &str| {
        let n: Vec<char> = needle.chars().collect();
        status
            .windows(n.len())
            .position(|w| w == n.as_slice())
            .expect("hint text") as u16
    };
    let help = "? / F1 help";
    let palette = ": / Ctrl+p commands";
    let (help_at, palette_at) = (find(help), find(palette));
    for dx in 0..help.chars().count() as u16 {
        let mut app = app_with(SAMPLE, false);
        let _ = render(&mut app, 100, 20);
        click(&mut app, help_at + dx, 19);
        let title = app.modal.as_ref().map(|m| m.title());
        assert_eq!(
            title.as_deref(),
            Some("Help"),
            "column {dx} of the help hint"
        );
    }
    for dx in [0, 4, palette.chars().count() as u16 - 1] {
        let mut app = app_with(SAMPLE, false);
        let _ = render(&mut app, 100, 20);
        click(&mut app, palette_at + dx, 19);
        let title = app.modal.as_ref().map(|m| m.title());
        assert_eq!(title.as_deref(), Some("Command palette"), "column {dx}");
    }
}

#[test]
fn prompt_scrolls_wide_characters_by_columns() {
    // 22 double-width characters in a field 36 columns wide.
    let text = "日本語のログを検索する文字列がとても長い場合";
    let mut app = app_with(SAMPLE, false);
    key(&mut app, '/');
    type_text(&mut app, text);
    let (lines, (cx, cy)) = render_with_cursor(&mut app, 40, 12);
    let row: Vec<char> = lines[cy as usize].chars().collect();
    // The cursor sits right after the last character (two cells wide).
    let last = row
        .iter()
        .rposition(|c| *c == '合')
        .expect("last char shown") as u16;
    assert_eq!(cx, last + 2, "{}", lines[cy as usize]);
    // And the field is used: no more was scrolled away than needed.
    let shown = row.iter().filter(|c| text.contains(**c)).count();
    assert!(shown >= 17, "only {shown} characters shown");
}

#[test]
fn colour_codes_in_a_log_are_not_drawn() {
    let log = "\x1b[2m2026-10-13 10:02:11\x1b[0m \x1b[32mINFO\x1b[0m server started\n\
               \x1b[2m2026-10-13 10:02:12\x1b[0m \x1b[1;31mERROR\x1b[0m connection reset\n";
    let mut app = app_with(log, false);
    settle(&mut app);
    let body = joined(&render(&mut app, 80, 10));
    assert!(
        body.contains("2026-10-13 10:02:12 ERROR connection reset"),
        "{body}"
    );
    assert!(!body.contains("[31m") && !body.contains("[0m"), "{body}");
    // The level was detected through the colour code.
    assert!(body.contains("1 errors"), "{body}");
}

#[test]
fn pasted_text_reaches_every_input() {
    let mut app = app_with(SAMPLE, false);
    // The palette starts over at the first match, as it does for typing.
    key(&mut app, ':');
    key_code(&mut app, KeyCode::Down);
    key_code(&mut app, KeyCode::Down);
    app.handle_paste("quit");
    match &app.modal {
        Some(Modal::Palette { input, selected }) => {
            assert_eq!((input.text.as_str(), *selected), ("quit", 0));
        }
        other => panic!("{other:?}"),
    }
    key_code(&mut app, KeyCode::Esc);
    // The source picker filters by what is pasted.
    app.do_action(Action::Sources);
    app.handle_paste("app");
    match &app.modal {
        Some(Modal::Sources { filter, .. }) => assert_eq!(filter.text, "app"),
        other => panic!("{other:?}"),
    }
    key_code(&mut app, KeyCode::Esc);
    key_code(&mut app, KeyCode::Esc);
    // And so does the filter of the templates view.
    key(&mut app, 't');
    key(&mut app, '/');
    app.handle_paste("disk quota");
    assert_eq!(app.tab().templates.filter.text, "disk quota");
}

#[test]
fn an_expanded_run_lists_lines_kept_by_inheritance() {
    // The frames have no level of their own: `level >= error` keeps them
    // because of the ERROR above, and expanding the run must agree.
    let text = "\
2026-10-13 10:00:00 INFO start
2026-10-13 10:00:01 ERROR boom
\tat frame 1
\tat frame 2
\tat frame 3
2026-10-13 10:00:02 INFO on
\tat frame 4
2026-10-13 10:00:03 ERROR again
";
    let spec = hem_core::filter::FilterSpec {
        level: Some(hem_core::Level::Error),
        ..Default::default()
    };
    let mut app = app_from(
        vec![Source::from_bytes("app.log", text.as_bytes().to_vec())],
        Config::default(),
        true,
        false,
        spec,
    );
    settle(&mut app);
    assert_eq!(app.tab().len(), 3);
    let row = app.tab().view.row(1).unwrap();
    assert_eq!((row.line(), row.count()), (2, 3));
    let lines: Vec<u64> = app.tab_mut().members(1).iter().map(|r| r.line()).collect();
    assert_eq!(lines, [2, 3, 4]);
}

#[test]
fn pins_do_not_move_to_other_lines_when_a_file_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.log"), dir.path().join("b.log"));
    std::fs::write(&a, "a one\na two\na three\n").unwrap();
    std::fs::write(&b, "b one\nb two\nb three\n").unwrap();
    let opts = hem_core::SourceOptions {
        poll_interval: Duration::from_millis(20),
        ..Default::default()
    };
    let sources = [&a, &b]
        .map(|p| Source::open(p, opts.clone()).unwrap())
        .to_vec();
    let mut app = app_from(sources, Config::default(), false, false, Default::default());
    app.merge_all();
    settle(&mut app);
    for (src, line) in [(0, 1), (1, 1), (1, 2)] {
        app.tab_mut()
            .toggle_pin(hem_core::view::Row::new(line, src, 1));
    }
    let gen = app.tab().view.generation();
    std::fs::write(&a, "").unwrap();
    std::fs::write(&a, "new one\nnew two\nnew three\nnew four\n").unwrap();
    let start = Instant::now();
    while app.tab().view.generation() == gen || app.tab().len() < 7 {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
        app.tick();
    }
    app.tick();
    // a.log starts over, so its pin is gone. b.log did not change.
    assert_eq!(app.tab().pins, [(1, 1), (1, 2)]);
    let told = app
        .notices
        .iter()
        .any(|n| n.text.contains("1 pin(s) removed"));
    assert!(told, "{:?}", app.notices);
}

#[test]
fn the_minimap_leads_to_the_lines_it_shows() {
    // No timestamps, so the minimap shows positions in the file. All
    // errors are in its last tenth.
    let text: String = (0..1000)
        .map(|i| format!("{} number {i}\n", if i >= 900 { "ERROR" } else { "INFO" }))
        .collect();
    let spec = hem_core::filter::FilterSpec {
        level: Some(hem_core::Level::Error),
        ..Default::default()
    };
    let mut app = app_from(
        vec![Source::from_bytes("app.log", text.into_bytes())],
        Config::default(),
        false,
        false,
        spec,
    );
    settle(&mut app);
    assert_eq!(app.tab().len(), 100);
    app.minimap = true;
    let lines = render(&mut app, 100, 43);
    let cell = |app: &App, want: usize| {
        hit_rect(
            app,
            |h| matches!(h, hem_tui::app::Hit::Minimap { cell, .. } if *cell == want),
        )
    };
    let Some(cells) = app.hits.iter().find_map(|(_, h)| match h {
        hem_tui::app::Hit::Minimap { cells, .. } => Some(*cells),
        _ => None,
    }) else {
        panic!("no minimap: {}", joined(&lines));
    };
    // The view starts at line 900, so that is where the marker is...
    let first = cell(&app, cells * 9 / 10);
    assert_ne!(
        lines[first.y as usize].chars().nth(first.x as usize),
        Some(' '),
        "{}",
        joined(&lines)
    );
    assert_eq!(
        lines[cell(&app, 0).y as usize]
            .chars()
            .nth(first.x as usize),
        Some(' ')
    );
    // ...and a click near the end goes near the end, not past it.
    let r = cell(&app, cells - 2);
    click(&mut app, r.x + 1, r.y);
    let line = app.tab().view.row(app.tab().cursor).unwrap().line();
    assert!((940..999).contains(&line), "line {line}");
}

#[test]
fn closing_the_merged_tab_stops_the_merge() {
    let sources = vec![
        Source::from_bytes("a.log", b"2026-10-13 10:00:00 INFO a\n".to_vec()),
        Source::from_bytes("b.log", b"2026-10-13 10:00:01 INFO b\n".to_vec()),
    ];
    let mut app = app_from(sources, Config::default(), false, false, Default::default());
    app.merge_all();
    settle(&mut app);
    let merged = match &app.tab().base {
        hem_core::view::Base::Merged(m) => std::sync::Arc::downgrade(m),
        _ => panic!("not merged"),
    };
    app.close_tab(app.active);
    let start = Instant::now();
    while merged.upgrade().is_some() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the merge is still running"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

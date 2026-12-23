//! Where a key, a paste or a turn of the wheel ends up when something is open
//! on top of the screen, or a question is waiting for its answer.

use super::*;

/// An app whose requests are refused at once: nothing here may reach the API.
fn app_on(screen: Screen) -> App {
    let client = cs_api::Client::builder()
        .base_url_str("http://127.0.0.1:1")
        .and_then(cs_api::ClientBuilder::build)
        .expect("client");
    let mut app = App::with_theme(client, "a@example.com".into(), ThemeKind::Cyber, None);
    app.screen = screen;
    app
}

async fn press(app: &mut App, code: KeyCode) {
    let key = event::KeyEvent::new(code, KeyModifiers::empty());
    app.handle_terminal_event(Event::Key(key)).await;
}

async fn ctrl(app: &mut App, c: char) {
    let key = event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    app.handle_terminal_event(Event::Key(key)).await;
}

async fn wheel_down(app: &mut App) {
    app.handle_terminal_event(Event::Mouse(event::MouseEvent {
        kind: event::MouseEventKind::ScrollDown,
        column: 40,
        row: 12,
        modifiers: KeyModifiers::empty(),
    }))
    .await;
}

fn drawn(app: &App) -> String {
    let backend = ratatui::backend::TestBackend::new(100, 24);
    let mut t = ratatui::Terminal::new(backend).expect("terminal");
    t.draw(|f| app.render(f)).expect("draw");
    let cells = t.backend().buffer().content.iter();
    cells.map(ratatui::buffer::Cell::symbol).collect()
}

fn journal() -> Screen {
    let note = serde_json::from_str(r#"{"noteId":"n1","content":"n1"}"#).expect("note");
    let mut s = JournalScreen::new();
    s.apply_initial(Ok((vec![note], None)));
    Screen::Journal(s)
}

fn post(body: &str) -> Screen {
    Screen::PostDetail(PostDetailScreen::new(Entry {
        post_id: "p".into(),
        content: body.into(),
        ..Default::default()
    }))
}

fn editor(text: &str) -> Screen {
    let purpose = EditorPurpose::NewBody {
        kind: ComposeKind::NewEntry,
        prefill_topics: Vec::new(),
    };
    Screen::Editor(EditorScreen::new(purpose, text))
}

#[tokio::test]
async fn any_other_key_answers_no_to_a_delete() {
    for other in [KeyCode::Esc, KeyCode::Char('?'), KeyCode::Right] {
        let mut app = app_on(journal());
        app.current_root = Some(RootKind::Journal);
        press(&mut app, KeyCode::Char('d')).await;
        assert!(app.screen.awaits_confirmation());
        press(&mut app, other).await;
        assert!(!app.screen.awaits_confirmation(), "{other:?}");
        press(&mut app, KeyCode::Esc).await;
        press(&mut app, KeyCode::Esc).await;
        press(&mut app, KeyCode::Char('y')).await;
        let kept = matches!(&app.screen, Screen::Journal(s) if s.notes.len() == 1);
        assert!(kept, "a `y` long after {other:?} deleted the note");
    }
}

#[tokio::test]
async fn the_wheel_scrolls_what_is_on_top() {
    let body: Vec<String> = (0..200).map(|i| format!("row{i}")).collect();
    let mut app = app_on(post(&body.join("\n")));
    app.back_stack.push(Screen::Feed(FeedScreen::new()));
    let before = drawn(&app);
    press(&mut app, KeyCode::Char('?')).await;
    let help = drawn(&app);
    for _ in 0..3 {
        wheel_down(&mut app).await;
    }
    assert_ne!(drawn(&app), help, "the help scrolled");
    app.help = None;
    assert_eq!(drawn(&app), before, "the post under it did not");
}

#[tokio::test]
async fn a_paste_does_not_go_through_the_menu() {
    let mut app = app_on(Screen::Login(LoginScreen::new(String::new())));
    press(&mut app, KeyCode::Esc).await;
    assert!(app.menu.is_some());
    app.handle_terminal_event(Event::Paste("hunter2".into()))
        .await;
    let Screen::Login(s) = &app.screen else {
        panic!("expected the login screen");
    };
    assert!(s.email.is_empty() && s.password.is_empty());
}

#[tokio::test]
async fn search_needs_someone_signed_in() {
    let mut app = app_on(Screen::Login(LoginScreen::new(String::new())));
    ctrl(&mut app, 'f').await;
    assert!(app.screen.is_login());
}

#[tokio::test]
async fn a_search_from_the_editor_does_not_cost_the_draft() {
    let mut app = app_on(editor("a long draft"));
    app.back_stack.push(Screen::Feed(FeedScreen::new()));
    app.current_root = Some(RootKind::Feed);
    ctrl(&mut app, 'f').await;
    assert!(matches!(app.screen, Screen::Search(_)));
    press(&mut app, KeyCode::Char('x')).await;
    press(&mut app, KeyCode::Enter).await;
    press(&mut app, KeyCode::Right).await;
    let kept = std::iter::once(&app.screen)
        .chain(&app.back_stack)
        .any(|s| matches!(s, Screen::Editor(e) if e.content() == "a long draft"));
    assert!(kept, "changing section from the search dropped it");
}

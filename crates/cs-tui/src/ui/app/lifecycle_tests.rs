//! Results that arrive late, on a covered screen, or after the account changed.
//!
//! Every request goes to a loopback server, never to the real API.

use super::*;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone)]
struct Seen {
    line: String,
    auth: String,
    body: String,
}
type Log = Arc<Mutex<Vec<Seen>>>;

/// One local server; `reply` answers (delay_ms, status, body).
async fn served(reply: impl Fn(&Seen) -> (u64, u16, String) + Send + Sync + 'static) -> (App, Log) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let log: Log = Arc::default();
    let (log2, reply) = (log.clone(), Arc::new(reply));
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let (log, reply) = (log2.clone(), reply.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let seen = loop {
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let field = |n: &str| {
                            head.lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case(n).then(|| v.trim().to_string())
                                })
                                .unwrap_or_default()
                        };
                        if body.len() >= field("content-length").parse().unwrap_or(0) {
                            let line = head.lines().next().unwrap_or_default();
                            break Seen {
                                line: line.trim_end_matches(" HTTP/1.1").to_string(),
                                auth: field("authorization"),
                                body: body.to_string(),
                            };
                        }
                    }
                    match s.read(&mut chunk).await {
                        Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                };
                let (delay, status, body) = reply(&seen);
                log.lock().unwrap().push(seen);
                tokio::time::sleep(Duration::from_millis(delay)).await;
                if status == 299 {
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                    let _ = s.write_all(format!("{head}{body}").as_bytes()).await;
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    return;
                }
                let out = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(out.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });
    let client = cs_api::Client::builder()
        .base_url_str(&base)
        .unwrap()
        .build()
        .unwrap();
    client.set_tokens(tokens("A")).await;
    (
        App::with_theme(client, "a@example.com".into(), ThemeKind::Cyber, None),
        log,
    )
}

fn tokens(who: &str) -> cs_api::Tokens {
    cs_api::Tokens {
        id_token: format!("id-{who}"),
        refresh_token: format!("refresh-{who}"),
        ..Default::default()
    }
}

async fn pump(app: &mut App, ms: u64) {
    let end = tokio::time::Instant::now() + Duration::from_millis(ms);
    while let Ok(Some(ev)) = tokio::time::timeout_at(end, app.bg_rx.recv()).await {
        app.handle_bg_event(ev);
    }
}

fn render(app: &App) -> String {
    let backend = ratatui::backend::TestBackend::new(100, 24);
    let mut t = ratatui::Terminal::new(backend).unwrap();
    t.draw(|f| app.render(f)).unwrap();
    let buffer = t.backend().buffer().clone();
    buffer.content.iter().map(|c| c.symbol()).collect()
}

async fn press(app: &mut App, code: KeyCode) {
    app.handle_terminal_event(Event::Key(event::KeyEvent::new(
        code,
        KeyModifiers::empty(),
    )))
    .await;
}

async fn ctrl(app: &mut App, c: char) {
    app.handle_terminal_event(Event::Key(event::KeyEvent::new(
        KeyCode::Char(c),
        KeyModifiers::CONTROL,
    )))
    .await;
}

fn entry(id: &str) -> Entry {
    Entry {
        post_id: id.into(),
        author_username: "alice".into(),
        content: "hi".into(),
        ..Default::default()
    }
}

fn conversation(id: &str) -> CmailConversation {
    CmailConversation {
        conversation_id: id.into(),
        other_user: cs_api::CmailUser {
            user_id: "u1".into(),
            username: "alice".into(),
            display_name: None,
            profile_picture_url: None,
            deleted: false,
        },
        last_message: None,
        last_message_at: None,
        unread_count: 0,
    }
}

fn topics_app(app: &mut App) {
    app.topics_cache = vec![Topic {
        slug: "music".into(),
        post_count: 1,
    }];
    app.topics_complete = true;
}

#[tokio::test]
async fn a_follow_waits_for_the_accounts_own_list() {
    let (mut app, log) = served(|r| {
        if r.line.starts_with("GET /v1/settings") {
            (
                400,
                200,
                r#"{"data":{"followedTopics":["a","b","c"]}}"#.into(),
            )
        } else {
            (0, 200, r#"{"data":{}}"#.into())
        }
    })
    .await;
    topics_app(&mut app);
    app.goto_root(RootKind::Topics);
    press(&mut app, KeyCode::Char('f')).await;
    pump(&mut app, 700).await;
    let patch = log
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.line.starts_with("PATCH"))
        .cloned();
    assert!(
        patch.is_none(),
        "PATCHed before the account's own list was known: {patch:?}"
    );
}

#[tokio::test]
async fn a_follow_after_a_failed_load_does_not_overwrite_the_list() {
    let (mut app, log) = served(|r| {
        if r.line.starts_with("GET /v1/settings") {
            (0, 500, r#"{"error":{"code":"X","message":"boom"}}"#.into())
        } else {
            (0, 200, r#"{"data":{}}"#.into())
        }
    })
    .await;
    topics_app(&mut app);
    app.goto_root(RootKind::Topics);
    pump(&mut app, 300).await;
    press(&mut app, KeyCode::Char('f')).await;
    pump(&mut app, 300).await;
    let patch = log
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.line.starts_with("PATCH"))
        .cloned();
    assert!(patch.is_none(), "PATCHed over an unread list: {patch:?}");
}

#[tokio::test]
async fn a_late_post_result_closes_only_its_own_form() {
    let (mut app, _log) = served(|_| (300, 200, r#"{"data":{"postId":"p1"}}"#.into())).await;
    app.screen = Screen::PostDetail(PostDetailScreen::new(entry("P")));
    app.push_screen(Screen::Compose(ComposeScreen::new(
        ComposeKind::NewEntry,
        "first".into(),
    )));
    press(&mut app, KeyCode::Enter).await;
    assert!(matches!(&app.screen, Screen::Compose(s) if s.submitting));
    press(&mut app, KeyCode::Esc).await;
    app.push_screen(Screen::Compose(ComposeScreen::new(
        ComposeKind::Reply {
            post_id: "P".into(),
            parent_reply_id: None,
        },
        "an hour of writing".into(),
    )));
    pump(&mut app, 600).await;
    assert!(
        matches!(&app.screen, Screen::Compose(s) if s.content == "an hour of writing"),
        "the unsent draft was closed by another post's result"
    );
}

#[tokio::test]
async fn a_post_refused_after_its_form_was_left_gives_the_text_back() {
    let (mut app, _log) = served(|_| {
        (
            200,
            400,
            r#"{"error":{"code":"VALIDATION_ERROR","message":"nope"}}"#.into(),
        )
    })
    .await;
    app.screen = Screen::PostDetail(PostDetailScreen::new(entry("P")));
    app.push_screen(Screen::Compose(ComposeScreen::new(
        ComposeKind::NewEntry,
        "first".into(),
    )));
    press(&mut app, KeyCode::Enter).await;
    press(&mut app, KeyCode::Esc).await;
    pump(&mut app, 500).await;
    assert!(render(&app).contains("not sent"), "{}", render(&app));

    // Composing again opens it with its text, not a blank editor.
    app.start_compose(ComposeKind::NewEntry, String::new())
        .await;
    assert!(
        matches!(&app.screen, Screen::Compose(s) if s.content == "first" && s.error.is_some()),
        "the refused text is gone"
    );
}

#[tokio::test]
async fn a_failed_cmail_send_is_shown_even_when_covered() {
    let (mut app, _log) = served(|r| {
        if r.line.starts_with("POST") {
            (
                200,
                500,
                r#"{"error":{"code":"X","message":"boom"}}"#.into(),
            )
        } else {
            (0, 200, r#"{"data":[]}"#.into())
        }
    })
    .await;
    app.current_root = Some(RootKind::Cmail);
    app.screen = Screen::Cmail(CmailScreen::for_open_conversation(conversation("c1")));
    press(&mut app, KeyCode::Char('c')).await;
    for c in "hello".chars() {
        press(&mut app, KeyCode::Char(c)).await;
    }
    press(&mut app, KeyCode::Enter).await;
    ctrl(&mut app, 'f').await;
    assert!(matches!(app.screen, Screen::Search(_)));
    pump(&mut app, 500).await;
    press(&mut app, KeyCode::Esc).await;
    let text = render(&app);
    assert!(matches!(app.screen, Screen::Cmail(_)));
    assert!(
        !text.contains("sending"),
        "still 'sending' though the server refused it"
    );
}

#[tokio::test]
async fn a_feed_covered_while_loading_still_loads() {
    let (mut app, _log) = served(|_| (200, 200, r#"{"data":[],"cursor":null}"#.into())).await;
    app.goto_root(RootKind::Feed);
    ctrl(&mut app, 'f').await;
    pump(&mut app, 500).await;
    press(&mut app, KeyCode::Esc).await;
    press(&mut app, KeyCode::Char('r')).await;
    pump(&mut app, 500).await;
    assert!(
        matches!(&app.screen, Screen::Feed(s) if !s.list.loading),
        "loading forever, and r does nothing"
    );
}

#[tokio::test]
async fn settings_covered_while_saving_still_settle() {
    let (mut app, _log) = served(|_| (200, 200, r#"{"data":{"filterNSFW":true}}"#.into())).await;
    app.goto_root(RootKind::Settings);
    pump(&mut app, 400).await;
    press(&mut app, KeyCode::Char(' ')).await;
    ctrl(&mut app, 'd').await;
    assert!(
        matches!(&app.screen, Screen::Settings(s) if s.submitting),
        "precondition"
    );
    ctrl(&mut app, 'f').await;
    pump(&mut app, 600).await;
    press(&mut app, KeyCode::Esc).await;
    assert!(
        matches!(&app.screen, Screen::Settings(s) if !s.submitting),
        "submitting forever: every settings key is dead"
    );
}

#[tokio::test]
async fn a_follow_result_reaches_a_covered_profile() {
    let (mut app, _log) = served(|_| (200, 200, r#"{"data":{"followId":"f"}}"#.into())).await;
    let mut p = ProfileScreen::new_for("alice".into());
    p.follow_action_pending = true;
    app.screen = Screen::Profile(p);
    ctrl(&mut app, 'f').await;
    app.handle_bg_event(BgEvent::ProfileFollowToggled {
        target: ProfileTarget::User("alice".into()),
        result: Ok(Some("f".into())),
    });
    press(&mut app, KeyCode::Esc).await;
    assert!(matches!(&app.screen, Screen::Profile(s) if !s.follow_action_pending));
}

#[tokio::test]
async fn a_delete_closes_the_deleted_post_only() {
    let (mut app, _log) = served(|_| (200, 200, r#"{"data":[]}"#.into())).await;
    app.screen = Screen::Bookmarks(BookmarksScreen::new());
    app.push_screen(Screen::PostDetail(PostDetailScreen::new(entry("A"))));
    press(&mut app, KeyCode::Char('d')).await;
    press(&mut app, KeyCode::Char('y')).await;
    press(&mut app, KeyCode::Esc).await;
    app.push_screen(Screen::PostDetail(PostDetailScreen::new(entry("B"))));
    app.handle_bg_event(BgEvent::EntryDeleted {
        post_id: "A".into(),
        result: Ok(()),
    });
    assert!(
        matches!(&app.screen, Screen::PostDetail(s) if s.entry.post_id == "B"),
        "deleting A closed B"
    );
}

#[tokio::test]
async fn a_post_that_arrives_after_the_reader_moved_on_stays_closed() {
    let (mut app, _log) = served(|_| (200, 200, r#"{"data":[]}"#.into())).await;
    app.screen = Screen::Feed(FeedScreen::new());
    app.push_screen(Screen::Editor(EditorScreen::new(
        EditorPurpose::NewBody {
            kind: ComposeKind::NewEntry,
            prefill_topics: vec![],
        },
        "draft",
    )));
    let late = app.nav - 1;
    app.handle_bg_event(BgEvent::OpenPostDetail {
        nav: late,
        result: Ok(entry("X")),
        highlight_reply_id: None,
    });
    let over_editor = matches!(app.screen, Screen::PostDetail(_));
    app.back_stack.clear();
    app.screen = Screen::Login(LoginScreen::new(String::new()));
    app.handle_bg_event(BgEvent::OpenPostDetail {
        nav: app.nav,
        result: Ok(entry("X")),
        highlight_reply_id: None,
    });
    let over_login = matches!(app.screen, Screen::PostDetail(_));
    assert!(
        !over_editor && !over_login,
        "over editor: {over_editor}, over login: {over_login}"
    );
}

#[tokio::test]
async fn a_pin_result_leaves_the_profile_form_open() {
    let (mut app, _log) = served(|r| {
        if r.line.starts_with("PATCH") {
            (400, 200, r#"{"data":{"id":"u","username":"me"}}"#.into())
        } else {
            (0, 200, r#"{"data":{"id":"u","username":"me"}}"#.into())
        }
    })
    .await;
    app.goto_root(RootKind::Profile);
    pump(&mut app, 200).await;
    let pin = ProfileUpdate {
        pinned_post_id: cs_api::Patch::Set("p".into()),
        ..Default::default()
    };
    app.spawn_update_own_profile(pin, None);
    press(&mut app, KeyCode::Char('e')).await;
    assert!(matches!(app.screen, Screen::EditProfile(_)), "precondition");
    for c in "typing my bio".chars() {
        press(&mut app, KeyCode::Char(c)).await;
    }
    pump(&mut app, 700).await;
    assert!(
        matches!(app.screen, Screen::EditProfile(_)),
        "the pin's result threw the form away"
    );
}

#[tokio::test]
async fn a_page_asked_for_before_a_reload_is_dropped() {
    let (mut app, _log) = served(|_| (200, 200, r#"{"data":[]}"#.into())).await;
    // Page 5 is asked for, the reader leaves the feed and comes back.
    app.screen = Screen::Feed(FeedScreen::new());
    app.handle_bg_event(BgEvent::FeedInitial(Ok((
        vec![entry("page1")],
        Some("to-2".into()),
    ))));
    app.handle_bg_event(BgEvent::FeedMore {
        after: Some("to-5".into()),
        result: Ok((vec![entry("page5")], Some("to-6".into()))),
    });
    let Screen::Feed(s) = &app.screen else {
        panic!()
    };
    assert_eq!(s.list.next_cursor.as_deref(), Some("to-2"));
}

#[tokio::test]
async fn a_setting_changed_during_the_reread_is_kept() {
    let (mut app, _log) = served(|r| {
        (
            if r.line.starts_with("GET") { 300 } else { 0 },
            200,
            r#"{"data":{"filterNSFW":true,"showFollowerCount":true}}"#.into(),
        )
    })
    .await;
    app.goto_root(RootKind::Settings);
    pump(&mut app, 500).await;
    press(&mut app, KeyCode::Char(' ')).await;
    ctrl(&mut app, 'd').await;
    pump(&mut app, 100).await;
    press(&mut app, KeyCode::Down).await;
    press(&mut app, KeyCode::Char(' ')).await;
    let changed = |app: &App| match &app.screen {
        Screen::Settings(s) => s.dirty.iter().filter(|d| **d).count(),
        _ => panic!(),
    };
    assert!(changed(&app) > 0, "precondition");
    pump(&mut app, 500).await;
    assert!(changed(&app) > 0, "the second toggle was silently undone");
}

fn message(id: &str, from: &str, image: Option<String>) -> CmailMessage {
    CmailMessage {
        id: id.into(),
        sender_id: from.into(),
        sender_username: from.into(),
        content: "x".into(),
        timestamp: 1,
        extras: cs_api::MessageExtras {
            image_url: image,
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn a_late_page_leaves_no_hole_after_leaving_and_returning() {
    let (mut app, _log) = served(|r| {
        let (delay, id, cur) = if r.line.contains("cursor=c4") {
            (600, "page5", "c5")
        } else {
            (50, "page1", "c1")
        };
        (
            delay,
            200,
            format!(r#"{{"data":[{{"postId":"{id}","authorId":"u","authorUsername":"a","content":"x","createdAt":"2026-01-01T00:00:00Z"}}],"cursor":"{cur}"}}"#),
        )
    })
    .await;
    let mut feed = FeedScreen::new();
    feed.apply_initial(Ok((vec![entry("page4")], Some("c4".into()))));
    app.screen = Screen::Feed(feed);
    app.current_root = Some(RootKind::Feed);
    press(&mut app, KeyCode::Down).await;
    assert!(
        matches!(&app.screen, Screen::Feed(s) if s.list.loading),
        "asked for page 5"
    );
    press(&mut app, KeyCode::Right).await;
    press(&mut app, KeyCode::Left).await;
    pump(&mut app, 900).await;
    let Screen::Feed(s) = &app.screen else {
        panic!()
    };
    let ids: Vec<_> = s.list.items.iter().map(|e| e.post_id.clone()).collect();
    assert_eq!(
        (ids, s.list.next_cursor.as_deref()),
        (vec!["page1".to_string()], Some("c1"))
    );
}

#[tokio::test]
async fn the_unread_stream_follows_the_signed_in_account() {
    use base64::Engine as _;
    let jwt = |uid: &str| {
        let p = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"user_id":"{uid}"}}"#));
        format!("h.{p}.s")
    };
    let (mut app, log) = served(|r| {
        if r.line.starts_with("GET /user_conversations") {
            (
                0,
                299,
                "event: put\ndata: {\"path\":\"/\",\"data\":null}\n\n".into(),
            )
        } else {
            (0, 200, r#"{"data":[]}"#.into())
        }
    })
    .await;
    let base = app.client.base_url().to_string();
    let t = |uid: &str| cs_api::Tokens {
        id_token: jwt(uid),
        refresh_token: "r".into(),
        rtdb_url: base.clone(),
        ..Default::default()
    };
    app.client.set_tokens(t("A")).await;
    app.enter_feed_initial();
    pump(&mut app, 3500).await;
    // What logout() and the next login do to the client and the pollers.
    app.client.clear_tokens().await;
    app.client.set_tokens(t("B")).await;
    app.enter_feed_initial();
    pump(&mut app, 4500).await;
    let subs: Vec<String> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.line.contains("user_conversations"))
        .map(|r| r.line.split('?').next().unwrap().to_string())
        .collect();
    assert!(
        subs.iter().any(|l| l.contains("/B.json")),
        "B is never subscribed: {subs:?}"
    );
}

#[tokio::test]
async fn both_badges_are_refreshed_on_a_second_login() {
    let (mut app, log) = served(|_| (0, 200, r#"{"data":[]}"#.into())).await;
    app.enter_feed_initial();
    pump(&mut app, 3600).await;
    log.lock().unwrap().clear();
    app.client.set_tokens(tokens("B")).await;
    app.enter_feed_initial();
    pump(&mut app, 1500).await;
    let log = log.lock().unwrap();
    let hit = |p: &str| log.iter().any(|r| r.line.contains(p));
    assert!(
        hit("unread-count") && hit("GET /v1/cmail"),
        "notifications: {}, cmail: {}",
        hit("unread-count"),
        hit("GET /v1/cmail")
    );
}

#[tokio::test]
async fn topics_covered_by_a_topic_feed_get_the_last_page() {
    let (mut app, _log) = served(|_| (0, 200, r#"{"data":[]}"#.into())).await;
    app.screen = Screen::Topics(TopicsScreen::new());
    app.push_screen(Screen::TopicFeed(TopicFeedScreen::new("music".into())));
    app.handle_bg_event(BgEvent::TopicsPrefetched {
        epoch: app.topics_epoch.load(Ordering::SeqCst),
        topics: vec![Topic {
            slug: "a".into(),
            post_count: 1,
        }],
        complete: true,
    });
    press(&mut app, KeyCode::Esc).await;
    let text = render(&app);
    assert!(!text.contains("loading"), "Topics loads forever: {text}");
}

#[tokio::test]
async fn a_late_started_conversation_leaves_the_open_one_alone() {
    let (mut app, _log) = served(|r| {
        if r.line.starts_with("POST") {
            (
                500,
                200,
                r#"{"data":{"conversationId":"bob","otherUser":{"userId":"u2","username":"bob"}}}"#
                    .into(),
            )
        } else {
            (0, 200, r#"{"data":[]}"#.into())
        }
    })
    .await;
    let mut s = CmailScreen::new();
    s.apply_conversations(Ok(vec![conversation("alice")]));
    app.screen = Screen::Cmail(s);
    app.current_root = Some(RootKind::Cmail);
    press(&mut app, KeyCode::Char('n')).await;
    for c in "bob".chars() {
        press(&mut app, KeyCode::Char(c)).await;
    }
    press(&mut app, KeyCode::Enter).await;
    press(&mut app, KeyCode::Esc).await;
    press(&mut app, KeyCode::Enter).await;
    press(&mut app, KeyCode::Char('c')).await;
    for c in "for alice".chars() {
        press(&mut app, KeyCode::Char(c)).await;
    }
    assert!(
        matches!(&app.screen, Screen::Cmail(s)
        if s.open_conversation_id() == Some("alice") && s.draft_for_test() == "for alice"),
        "precondition"
    );
    pump(&mut app, 900).await;
    let Screen::Cmail(s) = &app.screen else {
        panic!()
    };
    assert_eq!(
        (s.open_conversation_id(), s.draft_for_test()),
        (Some("alice"), "for alice")
    );
}

#[tokio::test]
async fn mail_in_a_second_thread_is_marked_read_too() {
    let (mut app, log) = served(|_| (0, 200, r#"{"data":[]}"#.into())).await;
    let live = |app: &mut App, conv: &str, id: &str| {
        app.handle_bg_event(BgEvent::CmailLive {
            conversation_id: conv.into(),
            epoch: app.cmail_stream_epoch.load(Ordering::SeqCst),
            updates: vec![CmailMessageUpdate::Full(message(id, "u1", None))],
        });
    };
    app.screen = Screen::Cmail(CmailScreen::for_open_conversation(conversation("c1")));
    live(&mut app, "c1", "m1");
    app.cmail_stream_epoch.fetch_add(1, Ordering::SeqCst);
    app.screen = Screen::Cmail(CmailScreen::for_open_conversation(conversation("c2")));
    pump(&mut app, 300).await;
    live(&mut app, "c2", "m2");
    pump(&mut app, CMAIL_READ_DEBOUNCE.as_millis() as u64 + 1500).await;
    let reads: Vec<_> = log.lock().unwrap().iter().map(|r| r.line.clone()).collect();
    assert!(
        reads.iter().any(|l| l.contains("c2")),
        "c2 never marked read: {reads:?}"
    );
}

#[tokio::test]
async fn mail_in_one_thread_is_marked_read() {
    let (mut app, log) = served(|_| (0, 200, r#"{"data":[]}"#.into())).await;
    app.screen = Screen::Cmail(CmailScreen::for_open_conversation(conversation("c2")));
    app.handle_bg_event(BgEvent::CmailLive {
        conversation_id: "c2".into(),
        epoch: app.cmail_stream_epoch.load(Ordering::SeqCst),
        updates: vec![CmailMessageUpdate::Full(message("m2", "u1", None))],
    });
    pump(&mut app, CMAIL_READ_DEBOUNCE.as_millis() as u64 + 500).await;
    assert!(log.lock().unwrap().iter().any(|r| r.line.contains("c2")));
}

#[tokio::test]
async fn a_feed_on_top_loads() {
    let (mut app, _log) = served(|_| (200, 200, r#"{"data":[],"cursor":null}"#.into())).await;
    app.goto_root(RootKind::Feed);
    pump(&mut app, 500).await;
    assert!(matches!(&app.screen, Screen::Feed(s) if !s.list.loading));
}

#[tokio::test]
async fn settings_on_top_save() {
    let (mut app, _log) = served(|_| (200, 200, r#"{"data":{"filterNSFW":true}}"#.into())).await;
    app.goto_root(RootKind::Settings);
    pump(&mut app, 400).await;
    press(&mut app, KeyCode::Char(' ')).await;
    ctrl(&mut app, 'd').await;
    pump(&mut app, 600).await;
    assert!(matches!(&app.screen, Screen::Settings(s) if !s.submitting));
}

#[tokio::test]
async fn every_cmail_picture_is_fetched() {
    let (mut app, log) = served(|_| (0, 200, "png".into())).await;
    let base = app.client.base_url().to_string();
    app.set_image_picker(Some(Picker::halfblocks()));
    app.images_on = true;
    app.screen = Screen::Cmail(CmailScreen::for_open_conversation(conversation("c1")));
    let msgs = (0..6)
        .map(|i| message(&format!("m{i}"), "u1", Some(format!("{base}img{i}.png"))))
        .collect();
    app.handle_bg_event(BgEvent::CmailMessages {
        conversation_id: "c1".into(),
        initial: true,
        result: Ok((msgs, None)),
    });
    pump(&mut app, 500).await;
    app.handle_bg_event(BgEvent::CmailLive {
        conversation_id: "c1".into(),
        epoch: app.cmail_stream_epoch.load(Ordering::SeqCst),
        updates: vec![CmailMessageUpdate::Full(message(
            "m9",
            "u1",
            Some(format!("{base}live.png")),
        ))],
    });
    pump(&mut app, 500).await;
    let got = log
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.line.contains(".png"))
        .count();
    assert_eq!(got, 7, "pictures fetched");
}

#[tokio::test]
async fn a_circ_delete_confirmed_under_search_removes_the_message() {
    let (mut app, _log) = served(|_| (0, 200, r#"{"data":[]}"#.into())).await;
    let mut c = CircScreen::new();
    c.apply_rooms(Ok(vec![CircRoom {
        id: "lobby".into(),
        slug: "lobby".into(),
        name: String::new(),
        last_message_at: None,
        sort_order: 0,
        online_count: 0,
    }]));
    c.open_room("lobby");
    c.apply_messages(
        "lobby",
        true,
        Ok((
            vec![CircMessage {
                id: "m1".into(),
                content: "secret".into(),
                timestamp: 1,
                ..Default::default()
            }],
            None,
        )),
    );
    app.screen = Screen::Circ(c);
    ctrl(&mut app, 'f').await;
    app.handle_bg_event(BgEvent::CircMessageDeleted {
        room_id: "lobby".into(),
        message_id: "m1".into(),
        result: Ok(()),
        already_deleted: false,
    });
    press(&mut app, KeyCode::Esc).await;
    let text = render(&app);
    assert!(
        !text.contains("secret"),
        "toast says deleted, message still shown"
    );
}

#[test]
fn revisions_of_a_note_left_behind_do_not_open() {
    use crate::ui::journal::DetailMode;
    let note = |id: &str| cs_api::Note {
        note_id: id.into(),
        author_id: String::new(),
        content: id.into(),
        topics: vec![],
        revision_number: 1,
        deleted: false,
        created_at: None,
    };
    let mut s = JournalScreen::new();
    s.apply_initial(Ok((vec![note("n1"), note("n2")], None)));
    s.selected = 1;
    s.apply_revisions("n1".into(), Ok((vec![], None)), false);
    assert_eq!(
        s.mode,
        DetailMode::Current,
        "n2 selected, n1's history shown"
    );
}

#[test]
fn a_guild_page_is_asked_for_once() {
    use crate::ui::guild_detail::{GuildIntent, GuildScreen};
    let k = |c| event::KeyEvent::new(c, KeyModifiers::empty());
    let thread = |id: &str| cs_api::GuildThread { entry: entry(id) };
    let mut s = GuildScreen::new("g".into());
    s.apply_guild(Ok(Guild {
        slug: "g".into(),
        ..Default::default()
    }));
    s.apply_threads_initial(Ok((vec![thread("t1")], Some("2".into()))));
    assert_eq!(s.handle_key(k(KeyCode::Down)), GuildIntent::LoadMore);
    // Tab to members (its first page lands, clearing the shared flag), back.
    s.handle_key(k(KeyCode::Tab));
    s.apply_members_initial(Ok((vec![], None)));
    s.handle_key(k(KeyCode::Tab));
    assert_ne!(
        s.handle_key(k(KeyCode::Down)),
        GuildIntent::LoadMore,
        "page 2 is asked for again while the first request is in flight"
    );
}

#[tokio::test]
async fn quick_topic_toggles_end_in_the_last_state() {
    let (mut app, log) = served(|r| {
        // The first save is slow, so the later toggles come while it is out.
        let first = r.body.contains("music");
        (if first { 200 } else { 0 }, 200, r#"{"data":{}}"#.into())
    })
    .await;
    topics_app(&mut app);
    app.topic_prefs_loaded = true;
    app.topic_prefs_known = true;
    app.goto_root(RootKind::Topics);
    press(&mut app, KeyCode::Char('f')).await;
    pump(&mut app, 50).await;
    press(&mut app, KeyCode::Char('f')).await;
    pump(&mut app, 600).await;
    let sent: Vec<_> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.line.starts_with("PATCH"))
        .map(|r| r.body.clone())
        .collect();
    assert_eq!(
        sent,
        [
            r#"{"followedTopics":["music"]}"#,
            r#"{"followedTopics":[]}"#
        ],
        "one save at a time, the last with the final list"
    );
}

#[tokio::test]
async fn one_accounts_mail_never_reaches_the_next() {
    let (mut app, _log) = served(|r| {
        if r.auth.ends_with("id-A") {
            (800, 200, r#"{"data":[{"conversationId":"x","otherUser":{"userId":"u","username":"A_secret_friend"},"unreadCount":3}]}"#.into())
        } else {
            (0, 200, r#"{"data":[]}"#.into())
        }
    })
    .await;
    app.goto_root(RootKind::Cmail);
    pump(&mut app, 100).await;
    app.logout().await;
    app.client.set_tokens(tokens("B")).await;
    app.goto_root(RootKind::Cmail);
    pump(&mut app, 1200).await;
    let Screen::Cmail(s) = &app.screen else {
        panic!()
    };
    let names: Vec<_> = s
        .conversations
        .items
        .iter()
        .map(|c| c.other_user.username.clone())
        .collect();
    assert!(
        names.is_empty(),
        "B sees A's conversations {names:?}, unread {}",
        app.cmail_unread_count
    );
}

#[tokio::test]
async fn a_post_refused_for_the_rate_limit_is_not_sent_later() {
    use std::sync::atomic::AtomicU32;
    let n = AtomicU32::new(0);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let posts = Arc::new(AtomicU32::new(0));
    let count = posts.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut b = [0u8; 8192];
            tokio::time::sleep(Duration::from_millis(50)).await;
            let got = s.read(&mut b).await.unwrap_or(0);
            if !b[..got].starts_with(b"POST /v1/posts") {
                continue;
            }
            count.fetch_add(1, Ordering::SeqCst);
            let out = if n.fetch_add(1, Ordering::SeqCst) == 0 {
                let body = r#"{"error":{"code":"RATE_LIMITED","message":"slow"}}"#;
                format!("HTTP/1.1 429 X\r\nRetry-After: 95\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            } else {
                let body = r#"{"data":{"postId":"p"}}"#;
                format!(
                    "HTTP/1.1 200 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = s.write_all(out.as_bytes()).await;
            let _ = s.shutdown().await;
        }
    });
    let client = cs_api::Client::builder()
        .base_url_str(&base)
        .unwrap()
        .build()
        .unwrap();
    client.set_tokens(tokens("A")).await;
    let mut app = App::with_theme(client, "a@example.com".into(), ThemeKind::Cyber, None);
    app.screen = Screen::Bookmarks(BookmarksScreen::new());
    app.push_screen(Screen::Compose(ComposeScreen::new(
        ComposeKind::NewEntry,
        "x".into(),
    )));
    press(&mut app, KeyCode::Enter).await;
    pump(&mut app, 400).await;
    app.toast = None;
    press(&mut app, KeyCode::Enter).await;
    let text = render(&app);
    assert!(text.contains("again later"), "{text}");
    assert!(
        matches!(&app.screen, Screen::Compose(s) if !s.submitting && s.content == "x"),
        "the form keeps the text"
    );
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    pump(&mut app, 500).await;
    assert_eq!(
        posts.load(Ordering::SeqCst),
        1,
        "told to try later, abandoned, and still posted"
    );
}

#[tokio::test]
async fn logout_forgets_a_followed_room_link() {
    let (mut app, _log) = served(|_| (0, 200, r#"{"data":[]}"#.into())).await;
    app.screen = Screen::Notifications(NotificationsScreen::new());
    app.circ_return_to = Some(RootKind::Notifications);
    app.pending_circ_room = Some("a-room".into());
    app.logout().await;
    assert_eq!(
        (app.circ_return_to, app.pending_circ_room.clone()),
        (None, None)
    );
}

#[tokio::test]
async fn a_draft_survives_a_dead_session() {
    let (mut app, _log) = served(|_| (0, 200, r#"{"data":[]}"#.into())).await;
    app.screen = Screen::Feed(FeedScreen::new());
    app.push_screen(Screen::Editor(EditorScreen::new(
        EditorPurpose::NewBody {
            kind: ComposeKind::NewEntry,
            prefill_topics: vec![],
        },
        "a long draft",
    )));
    app.handle_bg_event(BgEvent::ApiSignal(ApiSignal::SessionExpired));
    app.apply_pending_logout().await;
    assert!(app.screen.is_login() && app.back_stack.is_empty());
    assert!(render(&app).contains("Your draft is"), "{}", render(&app));

    app.enter_feed_initial();
    assert!(
        matches!(&app.screen, Screen::Editor(s) if s.content() == "a long draft"),
        "the draft is back after signing in"
    );
}

#[tokio::test]
async fn a_draft_is_not_handed_to_another_account() {
    let (mut app, _log) = served(|_| (0, 200, r#"{"data":[]}"#.into())).await;
    app.screen = Screen::Feed(FeedScreen::new());
    app.push_screen(Screen::Compose(ComposeScreen::new(
        ComposeKind::NewEntry,
        "private".into(),
    )));
    app.handle_bg_event(BgEvent::ApiSignal(ApiSignal::SessionExpired));
    app.apply_pending_logout().await;
    app.last_email = "b@example.com".into();
    app.enter_feed_initial();
    assert!(app.back_stack.is_empty() && app.drafts.is_none());
    assert!(!matches!(app.screen, Screen::Compose(_)));
}

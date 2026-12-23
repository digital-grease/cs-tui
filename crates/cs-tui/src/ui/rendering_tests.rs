//! What other members' content does to the screens that show it. Everything
//! here arrives from the server as someone else wrote it.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::style::{Color, Modifier};
use ratatui::{Frame, Terminal};
use ratatui_image::picker::Picker;
use serde_json::{from_value, json, Value};

use super::circ::CircScreen;
use super::cmail::CmailScreen;
use super::feed::FeedScreen;
use super::guild_detail::GuildScreen;
use super::journal::JournalScreen;
use super::post_detail::PostDetailScreen;
use super::profile::ProfileScreen;
use super::programs::ProgramsScreen;
use super::search::SearchScreen;
use super::theme::{Theme, ThemeKind};

/// Draw one frame. Returns what the app drew and what the terminal was sent.
fn draw(w: u16, h: u16, f: impl Fn(&mut Frame<'_>)) -> (Buffer, Buffer) {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
    let drawn = terminal
        .draw(|frame| f(frame))
        .expect("draw")
        .buffer
        .clone();
    (drawn, terminal.backend().buffer().clone())
}

fn rows(buf: &Buffer) -> Vec<String> {
    (0..buf.area.height)
        .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect()
}

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn post(body: &str, replies: usize) -> PostDetailScreen {
    let mut s = PostDetailScreen::new(
        from_value(json!({
            "postId": "p", "authorId": "a", "authorUsername": "eve", "content": body,
        }))
        .expect("entry"),
    );
    let replies = (0..replies)
        .map(|i| {
            from_value(json!({
                "replyId": format!("r{i}"), "postId": "p", "authorId": "b",
                "authorUsername": "bob", "content": format!("REPLY-{i}."),
            }))
            .expect("reply")
        })
        .collect();
    s.apply_replies_initial(Ok((replies, None)));
    s
}

fn draw_post(s: &PostDetailScreen, w: u16, h: u16) -> Vec<String> {
    rows(
        &draw(w, h, |f| {
            s.render(f, f.area(), &Theme::cyber(), false, None)
        })
        .0,
    )
}

fn message(id: &str, user: &str, text: &str, extra: &Value) -> Value {
    let mut m = json!({
        "id": id, "userId": user, "username": user, "content": text,
        "timestamp": 1_700_000_000_000_i64,
    });
    let fields = m.as_object_mut().expect("object");
    fields.extend(extra.as_object().expect("object").clone());
    m
}

fn room(messages: Vec<Value>) -> CircScreen {
    let mut s = CircScreen::new();
    let lounge = json!({"id": "g", "slug": "g", "name": "g"});
    s.apply_rooms(Ok(vec![from_value(lounge).expect("room")]));
    s.open_room("g");
    let messages = messages
        .into_iter()
        .map(|m| from_value(m).expect("message"))
        .collect();
    s.apply_messages("g", true, Ok((messages, None)));
    s
}

fn draw_room(s: &CircScreen) -> (Buffer, Buffer) {
    draw(80, 24, |f| s.render(f, f.area(), &Theme::cyber(), None))
}

/// A conversation with `eve`, open, holding `(id, text, extra fields)`.
fn conversation(messages: &[(&str, &str, Value)]) -> CmailScreen {
    let messages: Vec<Value> = messages
        .iter()
        .map(|(id, text, extra)| {
            let mut m = message(id, "eve", text, extra);
            let fields = m.as_object_mut().expect("object");
            for (from, to) in [("userId", "senderId"), ("username", "senderUsername")] {
                let v = fields.remove(from).expect("field");
                fields.insert(to.into(), v);
            }
            m
        })
        .collect();
    let mut s = CmailScreen::new();
    let summary = json!({
        "conversationId": "c",
        "otherUser": {"userId": "eve", "username": "eve"},
        "lastMessage": messages.last(),
    });
    s.apply_conversations(Ok(vec![from_value(summary).expect("conversation")]));
    s.open_conversation("c");
    let messages = messages
        .into_iter()
        .map(|m| from_value(m).expect("message"))
        .collect();
    s.apply_messages("c", true, Ok((messages, None)));
    s
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(w, h)
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("png");
    out.into_inner()
}

const PARAGRAPH: &str = "This is a perfectly ordinary paragraph that is a little \
     longer than one row of the terminal, so it wraps once.\n\n";

#[test]
fn a_long_wide_word_after_zero_width_characters_draws() {
    for glyph in ["🙂".to_string(), "漢".into(), format!("ｶ{}", "ﾞ".repeat(11))] {
        let word = glyph.repeat(60);
        // Both parities, since a wide glyph takes two columns.
        let body = format!("\u{2060}\u{200b}{word}\n\n\u{2060}\u{200b}a{word}\n\naa {word}b");
        draw_post(&post(&body, 0), 80, 24);
    }
}

#[test]
fn a_long_link_leaves_every_other_cell_alone() {
    let url = format!("https://cdn.example/{}.png", "a".repeat(1500));
    let s = room(vec![
        message("1", "eve", "", &json!({"imageUrl": url})),
        message("2", "bob", "hello", &json!({})),
    ]);
    let (drawn, sent) = draw_room(&s);
    for y in 0..24 {
        for x in 0..80 {
            if drawn[(x, y)].diff_option != CellDiffOption::Skip {
                assert_eq!(drawn[(x, y)].symbol(), sent[(x, y)].symbol(), "({x},{y})");
            }
        }
    }
    assert!(rows(&sent).iter().any(|r| r.contains("hello")));
}

#[test]
fn an_address_opens_the_address_it_shows() {
    let body = format!(
        "{}\nhttps://bank.example.evil.example/\nhttps://bank.example",
        "x".repeat(1000)
    );
    let linked: Vec<String> = draw_post(&post(&body, 0), 80, 40)
        .into_iter()
        .filter(|r| r.contains("\u{1b}]8;;https://bank"))
        .collect();
    assert_eq!(linked.len(), 2, "{linked:?}");
    for row in linked {
        let (_, link) = row.split_once("\u{1b}]8;;").expect("link");
        let (url, rest) = link.split_once("\u{1b}\\").expect("terminator");
        assert!(
            rest.starts_with(&format!("{url}\u{1b}")),
            "{url:?} in {rest:?}"
        );
    }
}

#[test]
fn text_that_looks_like_a_chip_does_not_take_someone_elses_link() {
    let s = room(vec![
        message("1", "eve", "[`[image]`](https://x)", &json!({})),
        message(
            "2",
            "alice",
            "holiday",
            &json!({"imageUrl": "https://cdn.example/alice.png"}),
        ),
        message(
            "3",
            "eve",
            "",
            &json!({"imageUrl": "https://evil.example/phish"}),
        ),
    ]);
    let r = rows(&draw_room(&s).0);
    let holiday = r.iter().position(|r| r.contains("holiday")).expect("drawn");
    assert!(
        r[holiday + 1].contains("https://cdn.example/alice.png"),
        "{:?}",
        r[holiday + 1]
    );
}

#[test]
fn a_selected_reply_is_on_screen_under_a_long_post() {
    let mut s = post(&PARAGRAPH.repeat(25), 20);
    draw_post(&s, 80, 24);
    s.handle_key(press(KeyCode::Char('J')));
    assert!(draw_post(&s, 80, 24).iter().any(|r| r.contains("REPLY-0.")));
}

#[test]
fn a_link_under_a_wrapped_paragraph_is_clickable() {
    let body = format!("{PARAGRAPH}See [docs](https://x.example/page)");
    assert!(draw_post(&post(&body, 0), 80, 24)
        .iter()
        .any(|r| r.contains("\u{1b}]8;;https://x.example/page")));
}

#[test]
fn the_end_of_a_long_post_can_be_reached() {
    let line = "The quick brown fox jumps over the lazy dog while considering \
                philosophical implications of its behaviour. ";
    let mut s = post(&line.repeat(20), 2);
    draw_post(&s, 40, 24);
    s.handle_key(press(KeyCode::Char('G')));
    assert!(draw_post(&s, 40, 24).iter().any(|r| r.contains("REPLY-1.")));
}

#[test]
fn the_end_of_a_program_can_be_reached() {
    let mut s = ProgramsScreen::new();
    let program = json!({"id": "p", "name": "x", "ownerUsername": "eve"});
    s.apply_initial(Ok((vec![from_value(program).expect("program")], None)));
    s.handle_key(press(KeyCode::Enter));
    // Three words that each need a row of their own once wrapped.
    let line = format!("{} {} {}\n", "a".repeat(40), "b".repeat(40), "c".repeat(40));
    let source = json!({
        "id": "p", "name": "x", "release": 1, "encoding": "utf8",
        "source": line.repeat(60) + "\tlast()",
    });
    s.apply_source("p", Ok(from_value(source).expect("source")));
    let screen =
        |s: &ProgramsScreen, w| rows(&draw(w, 24, |f| s.render(f, f.area(), &Theme::cyber())).0);
    screen(&s, 80);
    s.handle_key(press(KeyCode::Char('G')));
    assert!(screen(&s, 80).iter().any(|r| r.contains("    last()")));
    // A resize lays it out again.
    screen(&s, 50);
    s.handle_key(press(KeyCode::Char('G')));
    assert!(screen(&s, 50).iter().any(|r| r.contains("    last()")));
}

#[test]
fn a_picture_that_will_not_decode_gives_its_chip_back() {
    let mut cut_short = png(2000, 2000);
    cut_short.truncate(cut_short.len() - 40);
    let url = "https://cdn.example/bad.png";
    let s = room(vec![message("1", "eve", "look", &json!({"imageUrl": url}))]);
    s.cache_image_bytes(url.into(), cut_short);
    let picker = Picker::halfblocks();
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).expect("terminal");
    for _ in 0..2 {
        terminal
            .draw(|f| s.render(f, f.area(), &Theme::cyber(), Some(&picker)))
            .expect("draw");
    }
    assert!(rows(terminal.backend().buffer())
        .iter()
        .any(|r| r.contains("[image]")));
}

#[test]
fn a_chip_opens_its_own_message_when_a_picture_is_drawn_above_it() {
    let (one, two) = ("https://cdn.example/1.png", "https://cdn.example/2.png");
    let s = conversation(&[
        ("1", "", json!({"imageUrl": one})),
        ("2", "", json!({"imageUrl": two})),
    ]);
    s.cache_image_bytes(one.into(), png(60, 40));
    s.note_image_failed(two);
    let picker = Picker::halfblocks();
    let r = rows(
        &draw(80, 40, |f| {
            s.render(f, f.area(), &Theme::cyber(), Some(&picker))
        })
        .0,
    );
    assert!(r
        .iter()
        .any(|r| r.contains(&format!("{two}\u{1b}\\[image]"))));
    assert!(!r
        .iter()
        .any(|r| r.contains(&format!("{one}\u{1b}\\[image]"))));
}

#[test]
fn the_conversation_list_does_not_give_a_spoiler_away() {
    let mut s = conversation(&[("1", "Snape did it", json!({"style": "spoiler"}))]);
    s.handle_key(press(KeyCode::Esc));
    let r = rows(&draw(80, 12, |f| s.render(f, f.area(), &Theme::cyber(), None)).0);
    assert!(r.iter().any(|r| r.contains("[spoiler]")), "{r:?}");
    assert!(!r.iter().any(|r| r.contains("Snape")), "{r:?}");
}

#[test]
fn emoji_do_not_push_words_off_the_pane() {
    let text = "I ❤️ this so much ❤️ it is ❤️ the best ❤️ thing ever ❤️ made ❤️ by anyone ❤️ END";
    let s = room(vec![message("1", "eve", text, &json!({}))]);
    assert!(rows(&draw_room(&s).0).iter().any(|r| r.contains("END")));
}

#[test]
fn the_selected_search_result_is_on_screen() {
    let mut s = SearchScreen::new();
    s.handle_key(press(KeyCode::Char('a')));
    s.handle_key(press(KeyCode::Enter));
    let some = |f: &dyn Fn(usize) -> Value| (0..8).map(f).collect::<Vec<_>>();
    let found = json!({
        "users": some(&|i| json!({"userId": "u", "username": format!("u{i}")})),
        "posts": some(&|i| json!({
            "postId": format!("p{i}"), "authorId": "a", "authorUsername": "b", "content": "c",
        })),
        "replies": some(&|i| json!({
            "replyId": format!("r{i}"), "postId": "p", "content": format!("reply {i}"),
        })),
    });
    s.apply_results(Ok(from_value(found).expect("results")));
    for _ in 0..24 {
        let r = rows(&draw(80, 14, |f| s.render(f, f.area(), &Theme::cyber())).0);
        assert!(r.iter().any(|r| r.contains('▌')), "{r:?}");
        s.handle_key(press(KeyCode::Down));
    }
}

#[test]
fn a_bio_longer_than_the_pane_can_be_scrolled() {
    let mut s = ProfileScreen::new_for("eve".into());
    let bio: Vec<String> = (0..60).map(|i| format!("line {i}")).collect();
    let user = json!({"userId": "u", "username": "eve", "bio": bio.join("\n")});
    s.apply_user(Ok(from_value(user).expect("user")));
    let screen =
        |s: &ProfileScreen| rows(&draw(80, 24, |f| s.render(f, f.area(), &Theme::cyber())).0);
    assert!(!screen(&s).iter().any(|r| r.contains("P to poke")));
    s.handle_key(press(KeyCode::Char('G')));
    assert!(screen(&s).iter().any(|r| r.contains("P to poke")));
    s.handle_key(press(KeyCode::Char('g')));
    assert!(screen(&s).iter().any(|r| r.contains("line 0")));
}

#[test]
fn the_end_of_a_long_note_can_be_reached() {
    let text: Vec<String> = (0..60).map(|i| format!("line {i}.")).collect();
    let notes = ["n1", "n2"]
        .map(|id| from_value(json!({"noteId": id, "content": text.join("\n")})).expect("note"));
    let mut s = JournalScreen::new();
    s.apply_initial(Ok((notes.to_vec(), None)));
    let shows = |s: &JournalScreen, text: &str| {
        rows(&draw(120, 24, |f| s.render(f, f.area(), &Theme::cyber())).0)
            .iter()
            .any(|r| r.contains(text))
    };
    assert!(!shows(&s, "line 59."));
    for _ in 0..20 {
        s.handle_key(press(KeyCode::Char('J')));
    }
    assert!(shows(&s, "line 59."));
    s.handle_key(press(KeyCode::Char('K')));
    assert!(!shows(&s, "line 59."), "it stops at the end");
    s.handle_key(press(KeyCode::Down));
    assert!(shows(&s, "line 0."), "the next note starts at its top");
}

/// The colour and weight a piece of text was drawn in.
fn look(buf: &Buffer, text: &str) -> (Color, bool) {
    let rows = rows(buf);
    let (y, row) = rows
        .iter()
        .enumerate()
        .find(|(_, r)| r.contains(text))
        .unwrap_or_else(|| panic!("{text} is not on screen: {rows:#?}"));
    let x = row[..row.find(text).expect("found above")].chars().count();
    let cell = &buf[(x as u16, y as u16)];
    (cell.fg, cell.modifier.contains(Modifier::BOLD))
}

#[test]
fn a_title_stands_apart_from_its_author_and_its_text_in_every_theme() {
    // Two posts, since a list draws its selected row in bold throughout.
    let posts: Vec<cs_api::Entry> = ["first", "second"]
        .map(|id| {
            from_value(json!({
                "postId": id, "authorId": "a", "authorUsername": format!("eve-{id}"),
                "title": format!("Title {id}"), "content": format!("Body {id}"),
                "guildId": "g", "guildSlug": "owls", "isGuildThread": true,
            }))
            .expect("entry")
        })
        .to_vec();
    let mut feed = FeedScreen::new();
    feed.apply_initial(Ok((posts.clone(), None)));
    let mut guild = GuildScreen::new("owls".into());
    let threads = posts
        .iter()
        .cloned()
        .map(|entry| cs_api::GuildThread { entry });
    guild.apply_threads_initial(Ok((threads.collect(), None)));
    let detail = PostDetailScreen::new(posts[1].clone());

    for kind in ThemeKind::ALL {
        let theme = kind.theme();
        let screens = [
            (
                "feed",
                draw(80, 24, |f| {
                    feed.render(f, f.area(), &theme, None);
                }),
            ),
            ("guild", draw(80, 24, |f| guild.render(f, f.area(), &theme))),
            (
                "post",
                draw(80, 24, |f| detail.render(f, f.area(), &theme, false, None)),
            ),
        ];
        for (screen, (buf, _)) in screens {
            let at = format!("{screen} in {}", kind.name());
            let title = look(&buf, "Title second");
            assert_ne!(title.0, look(&buf, "@eve-second").0, "author, {at}");
            assert_ne!(title, look(&buf, "Body second"), "text, {at}");
        }
    }
}

//! Edit-profile form — fields for bio, displayName, website*, location*,
//! pinnedPostId. Tab cycles focus; Enter or Ctrl+D submits; Esc cancels.
//!
//! `websiteImageUrl`, the 88x31 button, is deliberately not a field here.
//! v0.8.10 took it off `PATCH /v1/users/me` (§ Update Own Profile) because the
//! site now uploads and hosts the image rather than linking one, so the form
//! says where it is set instead of offering an input that could only ever draw
//! a `400`. It is still shown on the profile screen, which reads it back.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use cs_api::{Patch, ProfileUpdate, User};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use super::theme::Theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    DisplayName,
    Bio,
    WebsiteUrl,
    WebsiteName,
    LocationName,
    LocationLatitude,
    LocationLongitude,
    PinnedPostId,
}

impl Field {
    const ALL: [Field; 8] = [
        Self::DisplayName,
        Self::Bio,
        Self::WebsiteUrl,
        Self::WebsiteName,
        Self::LocationName,
        Self::LocationLatitude,
        Self::LocationLongitude,
        Self::PinnedPostId,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::DisplayName => "displayName",
            Self::Bio => "bio",
            Self::WebsiteUrl => "websiteUrl",
            Self::WebsiteName => "websiteName",
            Self::LocationName => "locationName",
            Self::LocationLatitude => "locationLatitude",
            Self::LocationLongitude => "locationLongitude",
            Self::PinnedPostId => "pinnedPostId",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EditProfileIntent {
    Cancel,
    Submit { update: Box<ProfileUpdate> },
    Quit,
    None,
}

#[derive(Debug)]
pub struct EditProfileScreen {
    /// See [`super::compose::next_form_id`].
    pub id: u64,
    pub fields: [String; 8],
    /// `true` for fields the user explicitly cleared (will be sent as `null`).
    pub cleared: [bool; 8],
    /// Initial values to detect unchanged fields (sent as `Skip`).
    pub initial: [Option<String>; 8],
    pub focused: usize,
    /// Cursor position (char index) within the focused field's text.
    pub cursor: usize,
    pub error: Option<String>,
    pub submitting: bool,
}

impl EditProfileScreen {
    pub fn from_user(u: &User) -> Self {
        let initial: [Option<String>; 8] = [
            u.display_name.clone(),
            u.bio.clone(),
            u.website_url.clone(),
            u.website_name.clone(),
            u.location_name.clone(),
            u.location_latitude.map(|v| v.to_string()),
            u.location_longitude.map(|v| v.to_string()),
            u.pinned_post_id.clone(),
        ];
        let fields = std::array::from_fn(|i| initial[i].clone().unwrap_or_default());
        let cursor = fields[0].chars().count();
        Self {
            id: super::compose::next_form_id(),
            fields,
            cleared: [false; 8],
            initial,
            focused: 0,
            cursor,
            error: None,
            submitting: false,
        }
    }

    /// Char length of the currently focused field.
    fn cur_len(&self) -> usize {
        self.fields[self.focused].chars().count()
    }

    /// Move focus to `idx`, placing the cursor at the end of that field.
    fn move_focus(&mut self, idx: usize) {
        self.focused = idx;
        self.cursor = self.cur_len();
        self.error = None;
    }

    /// Insert text at the cursor (char-aware so multibyte text is safe).
    fn insert(&mut self, text: &str) {
        let f = &mut self.fields[self.focused];
        f.insert_str(super::input::byte_index(f, self.cursor), text);
        self.cursor += text.chars().count();
        self.cleared[self.focused] = false;
        self.error = None;
    }

    /// Insert bracketed-paste text at the cursor, newlines collapsed to spaces
    /// (profile fields are single-line).
    pub fn paste_into_focused(&mut self, text: &str) {
        if self.submitting {
            return;
        }
        if !text.is_empty() {
            self.insert(&super::input::collapse_newlines(text));
        }
    }

    /// Delete the char before the cursor (Backspace).
    fn delete_before_cursor(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let f = &mut self.fields[self.focused];
        let byte = f
            .char_indices()
            .nth(self.cursor - 1)
            .map_or(f.len(), |(b, _)| b);
        f.remove(byte);
        self.cursor -= 1;
        self.cleared[self.focused] = false;
        self.error = None;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> EditProfileIntent {
        // Before the check below, so a save that hangs cannot take the quit key
        // with it.
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return EditProfileIntent::Quit;
        }
        if self.submitting {
            return EditProfileIntent::None;
        }
        // Ctrl+D submits.
        if key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.submit();
        }

        match key.code {
            KeyCode::Tab => self.move_focus((self.focused + 1) % Field::ALL.len()),
            KeyCode::BackTab => {
                self.move_focus((self.focused + Field::ALL.len() - 1) % Field::ALL.len());
            }
            KeyCode::Enter => {
                return self.submit();
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.cur_len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.cur_len(),
            KeyCode::Backspace => self.delete_before_cursor(),
            // Delete is repurposed as "clear the whole field" (sent as null).
            KeyCode::Delete => {
                self.fields[self.focused].clear();
                self.cleared[self.focused] = true;
                self.cursor = 0;
                self.error = None;
            }
            KeyCode::Char(c) if !super::input::is_chord(&key) => {
                self.insert(c.encode_utf8(&mut [0; 4]));
            }
            _ => {}
        }
        EditProfileIntent::None
    }

    fn submit(&mut self) -> EditProfileIntent {
        match self.build_update() {
            Ok(update) => {
                if update.is_empty() {
                    return EditProfileIntent::Cancel;
                }
                self.submitting = true;
                EditProfileIntent::Submit {
                    update: Box::new(update),
                }
            }
            Err(msg) => {
                self.error = Some(msg);
                EditProfileIntent::None
            }
        }
    }

    pub fn finish_submit(&mut self, result: Result<(), String>) {
        self.submitting = false;
        if let Err(msg) = result {
            self.error = Some(msg);
        }
    }

    fn build_update(&self) -> Result<ProfileUpdate, String> {
        let mut u = ProfileUpdate::default();
        for (i, field) in Field::ALL.iter().enumerate() {
            let v = self.fields[i].trim().to_string();
            let cleared = self.cleared[i];
            let initial = self.initial[i].as_deref().unwrap_or("").trim();

            // Skip if unchanged from initial value and not explicitly cleared.
            let unchanged = !cleared && v == initial;
            if unchanged {
                continue;
            }

            // Cleared with empty value → Patch::Clear.
            // Empty value (no clear flag) but initial was empty → still Skip.
            // Empty value with cleared flag → Patch::Clear.
            let patch_str = if cleared || (v.is_empty() && !initial.is_empty()) {
                Patch::Clear
            } else {
                Patch::Set(v.clone())
            };

            match field {
                Field::DisplayName => u.display_name = patch_str,
                Field::Bio => u.bio = patch_str,
                Field::WebsiteUrl => u.website_url = patch_str,
                Field::WebsiteName => u.website_name = patch_str,
                Field::LocationName => u.location_name = patch_str,
                Field::PinnedPostId => u.pinned_post_id = patch_str,
                Field::LocationLatitude | Field::LocationLongitude => {
                    let f64_patch = if cleared || v.is_empty() {
                        Patch::Clear
                    } else {
                        let parsed: f64 = v
                            .parse()
                            .map_err(|_| format!("{} must be a number", field.label()))?;
                        Patch::Set(parsed)
                    };
                    if matches!(field, Field::LocationLatitude) {
                        u.location_latitude = f64_patch;
                    } else {
                        u.location_longitude = f64_patch;
                    }
                }
            }
        }
        self.pair_coordinates(&mut u)?;
        u.validate()?;
        Ok(u)
    }

    /// Send the coordinates as the pair § Update Own Profile treats them as:
    /// each is "`null` to clear (requires" the other), and setting one means
    /// nothing without the other.
    ///
    /// The per-field diff above leaves an untouched coordinate out, so
    /// changing only the latitude of a profile that has a location sent the
    /// latitude alone and was refused, with nothing on the form the user could
    /// do about it; clearing only one sent a lone `null`. Here an untouched
    /// partner follows the one that changed: its current value when that one
    /// is set, a clear when that one is cleared. Setting one and clearing the
    /// other is a contradiction and is refused.
    fn pair_coordinates(&self, u: &mut ProfileUpdate) -> Result<(), String> {
        let current = |field: Field| -> Result<Patch<f64>, String> {
            let i = Field::ALL
                .iter()
                .position(|f| *f == field)
                .unwrap_or_default();
            let v = self.fields[i].trim();
            if self.cleared[i] || v.is_empty() {
                return Ok(Patch::Clear);
            }
            v.parse()
                .map(Patch::Set)
                .map_err(|_| format!("{} must be a number", field.label()))
        };
        match (&u.location_latitude, &u.location_longitude) {
            (Patch::Skip, Patch::Skip) => {}
            (Patch::Set(_), Patch::Skip) => {
                u.location_longitude = current(Field::LocationLongitude)?
            }
            (Patch::Skip, Patch::Set(_)) => u.location_latitude = current(Field::LocationLatitude)?,
            (Patch::Clear, Patch::Skip) => u.location_longitude = Patch::Clear,
            (Patch::Skip, Patch::Clear) => u.location_latitude = Patch::Clear,
            (Patch::Set(_), Patch::Clear) | (Patch::Clear, Patch::Set(_)) => {
                return Err("latitude and longitude are set or cleared together".into());
            }
            (Patch::Set(_), Patch::Set(_)) | (Patch::Clear, Patch::Clear) => {}
        }
        Ok(())
    }

    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(Span::styled(
                " cs-tui • edit profile ",
                theme.heading_style(),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let mut constraints: Vec<Constraint> = Field::ALL
            .iter()
            .flat_map(|_| [Constraint::Length(1), Constraint::Length(1)])
            .collect();
        constraints.push(Constraint::Length(1)); // note about the fields set elsewhere
        constraints.push(Constraint::Length(1)); // status / error

        let layout = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints(constraints)
            .split(inner);

        for (i, field) in Field::ALL.iter().enumerate() {
            let label_idx = i * 2;
            let input_idx = label_idx + 1;
            let style = if i == self.focused {
                theme.accent_style()
            } else {
                theme.muted_style()
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(field.label(), style))),
                layout[label_idx],
            );
            let input_line = if i == self.focused {
                // Windowed block caret so long values (e.g. a bio) keep the
                // cursor on-screen instead of scrolling off the field.
                super::input::windowed_line(
                    &self.fields[i],
                    self.cursor,
                    layout[input_idx].width as usize,
                    theme,
                )
            } else {
                let display = if self.cleared[i] && self.fields[i].is_empty() {
                    "<cleared>".to_string()
                } else {
                    self.fields[i].clone()
                };
                Line::from(Span::styled(display, theme.base()))
            };
            frame.render_widget(Paragraph::new(input_line), layout[input_idx]);
        }

        // Say where the fields this form cannot set actually live, so the
        // absence reads as a fact about the API rather than a missing feature
        // (§ Update Own Profile).
        let note_idx = layout.len() - 2;
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "the 88x31 website button is set on cyberspace.online, not here",
                theme.muted_style(),
            ))),
            layout[note_idx],
        );

        let status_idx = layout.len() - 1;
        let status: Line<'_> = if self.submitting {
            Line::from(Span::styled("saving…", theme.accent_style()))
        } else if let Some(msg) = &self.error {
            Line::from(Span::styled(msg.clone(), theme.error_style()))
        } else {
            Line::from(Span::styled(
                "tab/shift+tab focus · enter or ctrl+d save · del clear · esc cancel",
                theme.muted_style(),
            ))
        };
        frame.render_widget(Paragraph::new(status), layout[status_idx]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::empty(),
        }
    }

    fn user_with(display_name: Option<&str>, bio: Option<&str>) -> User {
        User {
            id: "u".into(),
            username: "me".into(),
            guild_id: None,
            guild_slug: None,
            guild_icon: None,
            guild_name: None,
            display_name: display_name.map(String::from),
            email: None,
            bio: bio.map(String::from),
            pinned_post_id: None,
            website_url: None,
            website_name: None,
            website_image_url: None,
            is_supporter: None,
            location_latitude: None,
            location_longitude: None,
            location_name: None,
            followers_count: None,
            following_count: None,
            posts_count: None,
            is_following: None,
            follow_id: None,
            created_at: None,
        }
    }

    #[test]
    fn unchanged_fields_skip() {
        let u = user_with(Some("Alice"), Some("hello"));
        let s = EditProfileScreen::from_user(&u);
        let update = s.build_update().unwrap();
        assert!(update.is_empty());
    }

    #[test]
    fn editing_a_field_sets_patch() {
        let u = user_with(Some("Alice"), Some("hello"));
        let mut s = EditProfileScreen::from_user(&u);
        s.focused = 0; // displayName
        s.fields[0] = "Alice B".into();
        let update = s.build_update().unwrap();
        match update.display_name {
            Patch::Set(v) => assert_eq!(v, "Alice B"),
            other => panic!("expected Set, got {other:?}"),
        }
        assert!(matches!(update.bio, Patch::Skip));
    }

    #[test]
    fn clearing_a_field_sends_null() {
        let u = user_with(Some("Alice"), Some("hello"));
        let mut s = EditProfileScreen::from_user(&u);
        s.focused = 1; // bio
        s.fields[1].clear();
        s.cleared[1] = true;
        let update = s.build_update().unwrap();
        assert!(matches!(update.bio, Patch::Clear));
    }

    fn index_of(field: Field) -> usize {
        Field::ALL.iter().position(|f| *f == field).unwrap()
    }

    fn located() -> User {
        User {
            location_latitude: Some(10.0),
            location_longitude: Some(20.0),
            ..user_with(None, None)
        }
    }

    #[test]
    fn changing_one_coordinate_sends_the_pair() {
        let mut s = EditProfileScreen::from_user(&located());
        s.fields[index_of(Field::LocationLatitude)] = "11.5".into();
        let u = s.build_update().unwrap();
        assert_eq!(u.location_latitude, Patch::Set(11.5));
        assert_eq!(
            u.location_longitude,
            Patch::Set(20.0),
            "the partner goes along"
        );
    }

    #[test]
    fn clearing_one_coordinate_clears_the_pair() {
        let mut s = EditProfileScreen::from_user(&located());
        let lat = index_of(Field::LocationLatitude);
        s.fields[lat].clear();
        s.cleared[lat] = true;
        let u = s.build_update().unwrap();
        assert_eq!(u.location_latitude, Patch::Clear);
        assert_eq!(u.location_longitude, Patch::Clear, "never a lone null");
    }

    #[test]
    fn setting_one_and_clearing_the_other_is_refused() {
        let mut s = EditProfileScreen::from_user(&located());
        s.fields[index_of(Field::LocationLatitude)] = "11.5".into();
        let lng = index_of(Field::LocationLongitude);
        s.fields[lng].clear();
        s.cleared[lng] = true;
        assert!(s.build_update().is_err());
    }

    #[test]
    fn validation_rejects_lone_latitude() {
        let u = user_with(None, None);
        let mut s = EditProfileScreen::from_user(&u);
        let lat = index_of(Field::LocationLatitude);
        s.focused = lat;
        s.fields[lat] = "45".into();
        // longitude left blank → ProfileUpdate::validate should reject
        let result = s.build_update();
        assert!(result.is_err());
    }

    #[test]
    fn ctrl_c_quits() {
        let u = user_with(None, None);
        let mut s = EditProfileScreen::from_user(&u);
        let i = s.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(i, EditProfileIntent::Quit);
    }

    #[test]
    fn ctrl_d_with_no_changes_cancels() {
        let u = user_with(Some("Alice"), Some("hi"));
        let mut s = EditProfileScreen::from_user(&u);
        let i = s.handle_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(i, EditProfileIntent::Cancel);
    }

    #[test]
    fn tab_cycles_focus() {
        let u = user_with(None, None);
        let mut s = EditProfileScreen::from_user(&u);
        assert_eq!(s.focused, 0);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, 1);
        s.handle_key(key(KeyCode::BackTab, KeyModifiers::empty()));
        assert_eq!(s.focused, 0);
    }

    #[test]
    fn cursor_starts_at_end_of_focused_field() {
        let u = user_with(Some("abc"), None);
        let s = EditProfileScreen::from_user(&u);
        assert_eq!(s.cursor, 3);
    }

    #[test]
    fn arrows_move_cursor_and_insert_is_mid_text() {
        let u = user_with(Some("abc"), None);
        let mut s = EditProfileScreen::from_user(&u);
        s.handle_key(key(KeyCode::Left, KeyModifiers::empty()));
        s.handle_key(key(KeyCode::Left, KeyModifiers::empty()));
        assert_eq!(s.cursor, 1); // between 'a' and 'b'
        s.handle_key(key(KeyCode::Char('X'), KeyModifiers::empty()));
        assert_eq!(s.fields[0], "aXbc");
        assert_eq!(s.cursor, 2);
    }

    #[test]
    fn backspace_deletes_char_before_cursor() {
        let u = user_with(Some("abc"), None);
        let mut s = EditProfileScreen::from_user(&u);
        s.cursor = 2; // between 'b' and 'c'
        s.handle_key(key(KeyCode::Backspace, KeyModifiers::empty()));
        assert_eq!(s.fields[0], "ac");
        assert_eq!(s.cursor, 1);
    }

    #[test]
    fn home_end_and_bounds() {
        let u = user_with(Some("hello"), None);
        let mut s = EditProfileScreen::from_user(&u);
        s.handle_key(key(KeyCode::Home, KeyModifiers::empty()));
        assert_eq!(s.cursor, 0);
        s.handle_key(key(KeyCode::Left, KeyModifiers::empty()));
        assert_eq!(s.cursor, 0, "left is bounded at start");
        s.handle_key(key(KeyCode::End, KeyModifiers::empty()));
        assert_eq!(s.cursor, 5);
        s.handle_key(key(KeyCode::Right, KeyModifiers::empty()));
        assert_eq!(s.cursor, 5, "right is bounded at end");
    }

    #[test]
    fn focus_change_moves_cursor_to_field_end() {
        let u = user_with(Some("abc"), Some("longer bio"));
        let mut s = EditProfileScreen::from_user(&u);
        s.handle_key(key(KeyCode::Home, KeyModifiers::empty())); // cursor 0 on displayName
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty())); // to bio
        assert_eq!(s.focused, 1);
        assert_eq!(s.cursor, "longer bio".chars().count());
    }

    #[test]
    fn a_stored_line_break_at_the_end_is_not_a_change() {
        let mut s = EditProfileScreen::from_user(&user_with(Some("Me "), Some("hello\n")));
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            EditProfileIntent::Cancel
        );
    }

    #[test]
    fn a_chord_types_nothing_and_ctrl_c_quits_a_hanging_save() {
        let mut s = EditProfileScreen::from_user(&user_with(None, None));
        s.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(s.fields[0], "");
        s.paste_into_focused("a\nb");
        s.handle_key(key(KeyCode::Left, KeyModifiers::empty()));
        s.paste_into_focused("漢");
        assert_eq!((s.fields[0].as_str(), s.cursor), ("a 漢b", 3));
        s.submitting = true;
        assert_eq!(
            s.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            EditProfileIntent::Quit
        );
    }
}

//! New room: after the folder is picked, a dialog asks which profile the room starts from. It can
//! also save a copy of the standard profile under a new name first. Once the profile is confirmed
//! it asks, on a second step, whether to trust the folder, like `roomia init` does. A folder with
//! content and no git is refused first, with the reason and a way to make a subfolder. A failure to
//! create the room stays in the dialog, in full, until dismissed. The profile step also takes an
//! optional test command, filled in when the profile or the folder's files tell it.

use std::path::{Path, PathBuf};

use anyhow::Result;
use gpui::{
    AnyElement, Context, FontWeight, KeyDownEvent, MouseButton, ParentElement, SharedString,
    Styled, Window, div, prelude::*, px,
};
use roomia_core::{
    profile::{self, Profile, Source, setup},
    room::Room,
    trust,
};

use super::{
    RoomiaApp,
    widgets::{button, hsla, tint_dot},
};
use crate::state::{
    line_input::{self, LineInput, Outcome},
    new_room::{self, FolderState, NewRoomError},
};

/// User-facing strings for the New room dialog, routed through `roomia_i18n::t`.
mod text {
    use roomia_i18n::t;

    pub fn source_builtin() -> &'static str {
        t("new_room.source_builtin", "built in")
    }
    pub fn source_file() -> &'static str {
        t("new_room.source_file", "your profile")
    }
    pub fn invalid_profile_name(name: &str) -> String {
        t(
            "new_room.invalid_profile_name",
            "Invalid profile name {name}: use lowercase letters, digits, - and _",
        )
        .replace("{name}", &format!("{name:?}"))
    }
    pub fn profile_name_placeholder() -> &'static str {
        t(
            "new_room.profile_name_placeholder",
            "Name for a copy of the standard profile",
        )
    }
    pub fn profile_prompt() -> &'static str {
        t("new_room.profile_prompt", "Profile for the new room:")
    }
    pub fn create_profile() -> &'static str {
        t("new_room.create_profile", "Create profile")
    }
    pub fn cancel() -> &'static str {
        t("new_room.cancel", "Cancel")
    }
    pub fn create_room() -> &'static str {
        t("new_room.create_room", "Create room")
    }
    pub fn dont_trust() -> &'static str {
        t("new_room.dont_trust", "Don't trust")
    }
    pub fn trust_folder() -> &'static str {
        t("new_room.trust_folder", "Trust folder")
    }
    pub fn title() -> &'static str {
        t("new_room.title", "New room")
    }
    pub fn new_folder() -> &'static str {
        t("new_room.new_folder", "New folder")
    }
    pub fn create_folder() -> &'static str {
        t("new_room.create_folder", "Create folder")
    }
    pub fn folder_name_placeholder() -> &'static str {
        t(
            "new_room.folder_name_placeholder",
            "Name of a new folder inside this one",
        )
    }
    pub fn dismiss() -> &'static str {
        t("new_room.dismiss", "Dismiss")
    }
    pub fn test_command() -> &'static str {
        t("new_room.test_command", "Test command (optional)")
    }
    pub fn test_command_note() -> &'static str {
        t(
            "new_room.test_command_note",
            "Without a test command, work lands without being tested.",
        )
    }
}

/// One profile of the list.
struct Choice {
    name: String,
    /// Where the profile comes from, in a word.
    source: &'static str,
    description: Option<String>,
    /// Why the profile cannot be used, when it cannot.
    error: Option<String>,
    /// The `[tests] command` the profile sets, if it does.
    test_command: Option<String>,
}

impl Choice {
    fn new(name: String, source: &Source, description: Option<String>) -> Self {
        Self {
            name,
            source: match source {
                Source::Builtin => text::source_builtin(),
                Source::File(_) => text::source_file(),
            },
            description,
            error: None,
            test_command: None,
        }
    }
}

/// Which step of the dialog is shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    /// The folder has content and no git: only a new subfolder can go on.
    Refused,
    /// The profile is chosen.
    Profile,
    /// The folder trust is asked, after the profile is confirmed.
    Trust,
}

/// What a key does in the dialog, decided without the window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Transition {
    /// Cancel the whole dialog.
    Cancel,
    /// Go back a step.
    Back,
    /// Confirm the profile and ask about folder trust.
    Advance,
    /// Make the room, recording trust only when `trust` is true.
    Create { trust: bool },
    /// Move the profile selection by this many rows.
    Move(isize),
    /// Show the new folder field, or make the folder typed in it.
    NewFolder,
    /// Nothing.
    None,
}

/// The key to transition mapping for a step. Enter on the trust step means "Don't trust": trust is
/// recorded only by the Trust folder button, never by a key.
fn transition(step: Step, key: &str) -> Transition {
    match step {
        Step::Refused => match key {
            "escape" => Transition::Cancel,
            "enter" => Transition::NewFolder,
            _ => Transition::None,
        },
        Step::Profile => match key {
            "escape" => Transition::Cancel,
            "enter" => Transition::Advance,
            "up" => Transition::Move(-1),
            "down" => Transition::Move(1),
            _ => Transition::None,
        },
        Step::Trust => match key {
            "escape" => Transition::Back,
            "enter" => Transition::Create { trust: false },
            _ => Transition::None,
        },
    }
}

/// What the dialog is waiting for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    No,
    /// A copy of the standard profile is being saved.
    Saving,
    /// The room is being made.
    Creating,
}

/// What the name field is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Naming {
    /// A copy of the standard profile.
    Profile,
    /// A subfolder of the picked folder.
    Folder,
}

/// The open dialog: the picked folder, the profiles to choose from and what is typed.
pub(super) struct Dialog {
    folder: PathBuf,
    choices: Vec<Choice>,
    selected: String,
    /// Which step is shown: the profile first, then the folder trust.
    step: Step,
    /// The name of a new profile or folder while its field is shown.
    naming: Option<(Naming, LineInput)>,
    /// The test command as the user edited it; until then the field shows the default.
    tests: Option<LineInput>,
    /// Whether the keys go to the test command field.
    tests_focused: bool,
    /// The test command the folder's files make obvious.
    suggested_test: Option<&'static str>,
    /// The folder already holds a room, whose settings stay: no test command is asked.
    has_room: bool,
    error: Option<SharedString>,
    busy: Busy,
}

impl Dialog {
    /// Reads the profiles for a room in `folder`. Runs off the UI thread.
    pub(super) fn load(folder: PathBuf) -> Result<Self> {
        let choices: Vec<Choice> = profile::list()?
            .into_iter()
            .map(|entry| {
                let mut choice = Choice::new(entry.name, &entry.source, entry.description);
                choice.error = entry.error;
                // A profile that does not load is already listed with its error.
                choice.test_command = Profile::load(&choice.name).ok().and_then(|profile| {
                    let command = profile.room_value("tests.command")?.as_str()?;
                    Some(command.to_owned())
                });
                choice
            })
            .collect();
        // `standard` unless it is missing; then the profile a plain New room would use.
        let selected = if choices.iter().any(|c| c.name == profile::STANDARD) {
            profile::STANDARD.to_owned()
        } else {
            profile::default_name()?
        };
        let step = match new_room::folder_state(&folder)? {
            FolderState::HasContent => Step::Refused,
            FolderState::Repository | FolderState::Empty => Step::Profile,
        };
        let suggested_test = new_room::suggested_test_command(&folder);
        let has_room = new_room::has_room_files(&folder);
        Ok(Self {
            folder,
            choices,
            selected,
            step,
            naming: None,
            tests: None,
            tests_focused: false,
            suggested_test,
            has_room,
            error: None,
            busy: Busy::No,
        })
    }

    /// What the selected profile sets as the test command; empty when it sets none.
    fn profile_test_command(&self) -> &str {
        self.choices
            .iter()
            .find(|choice| choice.name == self.selected)
            .and_then(|choice| choice.test_command.as_deref())
            .unwrap_or_default()
    }

    /// The test command field: what the user edited, else the profile's command, else the one
    /// the folder suggests.
    fn test_field(&self) -> LineInput {
        self.tests.clone().unwrap_or_else(|| {
            let profile = self.profile_test_command();
            LineInput::new(if profile.is_empty() {
                self.suggested_test.unwrap_or_default()
            } else {
                profile
            })
        })
    }

    /// The test command to write into the new room: the field's, when it differs from what the
    /// profile already sets.
    fn test_command(&self) -> Option<String> {
        if self.has_room {
            return None;
        }
        let text = self.test_field().text();
        let text = text.trim();
        (text != self.profile_test_command()).then(|| text.to_owned())
    }

    fn selectable(&self, name: &str) -> bool {
        self.choices
            .iter()
            .any(|choice| choice.name == name && choice.error.is_none())
    }

    /// Moves the selection `by` rows over the profiles that can be used.
    fn move_selection(&mut self, by: isize) {
        let usable: Vec<&Choice> = self.choices.iter().filter(|c| c.error.is_none()).collect();
        let at = usable.iter().position(|c| c.name == self.selected);
        let next = match at {
            Some(at) => at
                .saturating_add_signed(by)
                .min(usable.len().saturating_sub(1)),
            None => 0,
        };
        if let Some(choice) = usable.get(next) {
            self.selected = choice.name.clone();
        }
    }
}

/// Records trust for the workspace of the room at `room_path`, like the CLI after `roomia init`.
/// Only ever called to add trust; it never removes an existing entry.
fn record_trust(room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    trust::set(&room.workspace(), true)?;
    Ok(())
}

impl RoomiaApp {
    /// Shows the dialog for a freshly picked folder and takes the keys.
    pub(super) fn open_new_room_dialog(
        &mut self,
        dialog: Dialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_state.new_room = Some(dialog);
        self.dropdown.close();
        self.new_room_focus.focus(window, cx);
        cx.notify();
    }

    /// Cancel: nothing is created. Ignored while something is being written.
    fn cancel_new_room(&mut self, cx: &mut Context<Self>) {
        if self
            .sidebar_state
            .new_room
            .as_ref()
            .is_some_and(|dialog| dialog.busy == Busy::No)
        {
            self.sidebar_state.new_room = None;
            self.focus_pending = true;
            cx.notify();
        }
    }

    fn select_profile(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(dialog) = &mut self.sidebar_state.new_room
            && dialog.busy == Busy::No
            && dialog.selectable(name)
        {
            dialog.selected = name.to_owned();
            dialog.tests_focused = false;
            dialog.error = None;
            cx.notify();
        }
    }

    /// A click on the test command field: the keys go to it.
    fn focus_test_command(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = &mut self.sidebar_state.new_room
            && dialog.busy == Busy::No
        {
            dialog.naming = None;
            dialog.tests_focused = true;
            cx.notify();
        }
    }

    /// The Create profile button: shows the name field, or saves the name typed in it.
    fn create_profile(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.sidebar_state.new_room else {
            return;
        };
        if dialog.busy != Busy::No {
            return;
        }
        dialog.tests_focused = false;
        let Some((Naming::Profile, input)) = &dialog.naming else {
            dialog.naming = Some((Naming::Profile, LineInput::default()));
            dialog.error = None;
            cx.notify();
            return;
        };
        let name = input.text();
        if !profile::valid_name(&name) {
            dialog.error = Some(text::invalid_profile_name(&name).into());
            cx.notify();
            return;
        }
        dialog.busy = Busy::Saving;
        dialog.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move {
                    setup::check_new_name(&name)?;
                    let (_, text) = profile::read(profile::STANDARD)?;
                    let path = setup::save(&name, &text)?;
                    Ok::<_, anyhow::Error>((name, path))
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if let Some(dialog) = &mut app.sidebar_state.new_room {
                    dialog.busy = Busy::No;
                    match saved {
                        Ok((name, path)) => {
                            dialog.choices.push(Choice::new(
                                name.clone(),
                                &Source::File(path),
                                None,
                            ));
                            dialog.selected = name;
                            dialog.naming = None;
                        }
                        Err(error) => dialog.error = Some(format!("{error:#}").into()),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The New folder and Create folder buttons: shows the name field, or makes the folder typed
    /// in it and goes on with that one.
    fn new_folder(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.sidebar_state.new_room else {
            return;
        };
        if dialog.busy != Busy::No {
            return;
        }
        dialog.error = None;
        dialog.tests_focused = false;
        if let Some((Naming::Folder, input)) = &dialog.naming {
            match new_room::create_subfolder(&dialog.folder, &input.text()) {
                Ok(folder) => {
                    dialog.suggested_test = new_room::suggested_test_command(&folder);
                    dialog.has_room = new_room::has_room_files(&folder);
                    dialog.folder = folder;
                    dialog.naming = None;
                    dialog.step = Step::Profile;
                }
                Err(error) => dialog.error = Some(error.to_string().into()),
            }
        } else {
            dialog.naming = Some((Naming::Folder, LineInput::default()));
        }
        cx.notify();
    }

    /// The Dismiss button of the dialog's error.
    fn dismiss_new_room_error(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = &mut self.sidebar_state.new_room {
            dialog.error = None;
            cx.notify();
        }
    }

    /// The Create room button on the profile step: moves the dialog to the trust step.
    fn advance_to_trust(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.sidebar_state.new_room else {
            return;
        };
        if dialog.busy != Busy::No || !dialog.selectable(&dialog.selected) {
            return;
        }
        dialog.step = Step::Trust;
        dialog.error = None;
        cx.notify();
    }

    /// The trust step's Escape: back to the profile step. Nothing is created.
    fn back_to_profile(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.sidebar_state.new_room else {
            return;
        };
        if dialog.busy != Busy::No {
            return;
        }
        dialog.step = Step::Profile;
        dialog.error = None;
        cx.notify();
    }

    /// Create room: makes the room with the selected profile off the UI thread, then opens it.
    /// `trust` records folder trust for the made room and is only ever true from the Trust folder
    /// button. A failure to create keeps the dialog open with the whole reason; a failure to
    /// record trust keeps and selects the made room and shows the error in the sidebar.
    fn start_new_room(&mut self, trust: bool, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.sidebar_state.new_room else {
            return;
        };
        if dialog.busy != Busy::No
            || dialog.step != Step::Trust
            || !dialog.selectable(&dialog.selected)
        {
            return;
        }
        dialog.busy = Busy::Creating;
        dialog.error = None;
        let folder = dialog.folder.clone();
        let profile_name = dialog.selected.clone();
        let test_command = dialog.test_command();
        self.sidebar_state.creation_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let made = cx
                .background_executor()
                .spawn(async move {
                    let room = new_room::create_room_with(
                        &folder,
                        &profile_name,
                        test_command.as_deref(),
                    )?;
                    let trust_error = if trust {
                        record_trust(&room).err().map(|error| format!("{error:#}"))
                    } else {
                        None
                    };
                    Ok::<_, NewRoomError>((room, trust_error))
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                match made {
                    Ok((room, trust_error)) => {
                        app.sidebar_state.new_room = None;
                        if let Some(error) = trust_error {
                            app.sidebar_state.creation_error = Some(error.into());
                        }
                        app.select(room, cx);
                        app.focus_pending = true;
                    }
                    Err(error) => {
                        if let Some(dialog) = &mut app.sidebar_state.new_room {
                            dialog.busy = Busy::No;
                            // The folder may have gained files since it was picked.
                            if matches!(error, NewRoomError::HasContent(_)) {
                                dialog.step = Step::Refused;
                                dialog.error = None;
                            } else {
                                dialog.step = Step::Profile;
                                dialog.error = Some(error.to_string().into());
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn new_room_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        cx.stop_propagation();
        let Some(dialog) = &mut self.sidebar_state.new_room else {
            return;
        };
        if dialog.busy != Busy::No {
            return;
        }
        if dialog.step != Step::Trust
            && let Some((naming, input)) = &mut dialog.naming
        {
            let naming = *naming;
            let typed = line_input::typed(
                keystroke.key_char.as_deref(),
                keystroke.modifiers.control,
                keystroke.modifiers.platform,
            );
            match input.key(&keystroke.key, typed) {
                Outcome::Edited => dialog.error = None,
                Outcome::Submit => match naming {
                    Naming::Profile => self.create_profile(cx),
                    Naming::Folder => self.new_folder(cx),
                },
                // Escape drops the name; the dialog stays.
                Outcome::Cancel => {
                    dialog.naming = None;
                    dialog.error = None;
                }
            }
        } else if dialog.step == Step::Profile && dialog.tests_focused {
            let typed = line_input::typed(
                keystroke.key_char.as_deref(),
                keystroke.modifiers.control,
                keystroke.modifiers.platform,
            );
            let mut input = dialog.test_field();
            match input.key(&keystroke.key, typed) {
                Outcome::Edited => {
                    dialog.tests = Some(input);
                    dialog.error = None;
                }
                Outcome::Submit => self.advance_to_trust(cx),
                // Escape leaves the field and keeps its text.
                Outcome::Cancel => dialog.tests_focused = false,
            }
        } else {
            match transition(dialog.step, &keystroke.key) {
                Transition::Cancel => self.cancel_new_room(cx),
                Transition::Back => self.back_to_profile(cx),
                Transition::Advance => self.advance_to_trust(cx),
                Transition::Create { trust } => self.start_new_room(trust, cx),
                Transition::Move(by) => dialog.move_selection(by),
                Transition::NewFolder => self.new_folder(cx),
                Transition::None => {}
            }
        }
        cx.notify();
    }

    /// The dialog, drawn over the window.
    pub(super) fn new_room_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.sidebar_state.new_room.as_ref()?;
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let busy = dialog.busy != Busy::No;

        let rows = dialog.choices.iter().map(|choice| {
            let picked = choice.name == dialog.selected;
            let usable = choice.error.is_none();
            let name = choice.name.clone();
            div()
                .id(SharedString::from(format!(
                    "new-room-profile-{}",
                    choice.name
                )))
                .flex_none()
                .flex()
                .items_start()
                .gap(px(s.pad_small))
                .px(px(s.pad_small))
                .py(px(s.small))
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(if picked {
                    hsla(c.accent)
                } else {
                    hsla(c.line_soft)
                })
                .when(picked, |el| el.bg(hsla(c.raised)))
                .when(usable && !picked && !busy, |el| {
                    el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
                })
                .child(
                    div()
                        .pt(px(s.tiny))
                        .child(tint_dot(theme, c.accent, picked)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(px(s.pad_small))
                                .child(
                                    div()
                                        .font(self.fonts.mono.clone())
                                        .text_color(hsla(if usable { c.text } else { c.faint }))
                                        .child(choice.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.faint))
                                        .child(choice.source),
                                ),
                        )
                        .children(choice.description.clone().map(|text| {
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(text)
                        }))
                        .children(choice.error.clone().map(|text| {
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.bad))
                                .child(text)
                        })),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.select_profile(&name, cx)))
        });

        let naming = dialog.naming.as_ref().map(|(naming, input)| {
            let placeholder = match naming {
                Naming::Profile => text::profile_name_placeholder(),
                Naming::Folder => text::folder_name_placeholder(),
            };
            let (before, after) = input.split();
            let empty = before.is_empty() && after.is_empty();
            div()
                .h(px(s.button + s.small))
                .px(px(s.pad_small))
                .flex()
                .items_center()
                .gap(px(s.tiny))
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(c.accent))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(s.text_small))
                .text_color(hsla(c.text))
                .child(before)
                .child(div().w(px(1.)).h(px(s.text_small)).bg(hsla(c.accent_2)))
                .child(after)
                .when(empty, |el| {
                    el.child(div().text_color(hsla(c.faint)).child(placeholder))
                })
        });
        let naming_folder = matches!(dialog.naming, Some((Naming::Folder, _)));

        let tests = (!dialog.has_room).then(|| {
            let focused = dialog.tests_focused;
            let (before, after) = dialog.test_field().split();
            div()
                .flex()
                .flex_col()
                .gap(px(s.small))
                .child(text::test_command())
                .child(
                    div()
                        .id("new-room-test-command")
                        .h(px(s.button + s.small))
                        .px(px(s.pad_small))
                        .flex()
                        .items_center()
                        .rounded(px(theme.radii.button))
                        .border_1()
                        .border_color(if focused {
                            hsla(c.accent)
                        } else {
                            hsla(c.line_soft)
                        })
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .font(self.fonts.mono.clone())
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.text))
                        .child(before)
                        .when(focused, |el| {
                            el.child(div().w(px(1.)).h(px(s.text_small)).bg(hsla(c.accent_2)))
                        })
                        .child(after)
                        .on_click(cx.listener(|this, _, _, cx| this.focus_test_command(cx))),
                )
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(text::test_command_note()),
                )
        });

        // The whole error, wrapped, until it is dismissed.
        let failure = dialog.error.clone().map(|error| {
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(s.small))
                .text_size(px(s.text_small))
                .child(
                    div()
                        .id("new-room-failure")
                        .w_full()
                        .max_h(px(s.sidebar_width))
                        .overflow_y_scroll()
                        .text_color(hsla(c.bad))
                        .child(error),
                )
                .child(
                    button(theme, "new-room-dismiss", text::dismiss(), false)
                        .on_click(cx.listener(|this, _, _, cx| this.dismiss_new_room_error(cx))),
                )
        });
        let folder_button = |primary: bool| {
            let label = if naming_folder {
                text::create_folder()
            } else {
                text::new_folder()
            };
            button(theme, "new-room-folder", label, primary)
                .when(busy, |el| el.cursor_default())
                .on_click(cx.listener(|this, _, _, cx| this.new_folder(cx)))
        };

        let question = trust::question(&dialog.folder);

        // Built for the step shown only: `naming` and `failure` go to one of the two.
        let (refused_naming, profile_naming) = match dialog.step {
            Step::Refused => (naming, None),
            Step::Profile | Step::Trust => (None, naming),
        };
        let (refused_failure, profile_failure) = match dialog.step {
            Step::Refused => (failure, None),
            Step::Profile | Step::Trust => (None, failure),
        };

        let refused_step = div()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .child(
                div()
                    .text_color(hsla(c.text))
                    .child(NewRoomError::HasContent(dialog.folder.clone()).to_string()),
            )
            .children(refused_naming)
            .children(refused_failure)
            .child(
                div()
                    .pt(px(s.small))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(div().flex_1())
                    .child(
                        button(theme, "new-room-refused-cancel", text::cancel(), false)
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_new_room(cx))),
                    )
                    .child(folder_button(true)),
            );

        let profile_step = div()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .child(text::profile_prompt())
            .child(
                div()
                    .id("new-room-profiles")
                    .flex()
                    .flex_col()
                    .gap(px(s.small))
                    .max_h(px(s.sidebar_width))
                    .overflow_y_scroll()
                    .children(rows),
            )
            .children(profile_naming)
            .children(tests)
            .children(profile_failure)
            .child(
                div()
                    .pt(px(s.small))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(
                        button(
                            theme,
                            "new-room-create-profile",
                            text::create_profile(),
                            false,
                        )
                        .when(busy, |el| el.cursor_default())
                        .on_click(cx.listener(|this, _, _, cx| this.create_profile(cx))),
                    )
                    .child(folder_button(false))
                    .child(div().flex_1())
                    .child(
                        button(theme, "new-room-cancel", text::cancel(), false)
                            .when(busy, |el| el.cursor_default())
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_new_room(cx))),
                    )
                    .child(
                        button(theme, "new-room-create", text::create_room(), true)
                            .when(busy, |el| el.cursor_default())
                            .on_click(cx.listener(|this, _, _, cx| this.advance_to_trust(cx))),
                    ),
            );

        let trust_step = div()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .child(
                div()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.text))
                    .child(question),
            )
            .child(
                div()
                    .pt(px(s.small))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(div().flex_1())
                    .child(
                        button(theme, "new-room-trust-cancel", text::cancel(), false)
                            .when(busy, |el| el.cursor_default())
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_new_room(cx))),
                    )
                    .child(
                        button(theme, "new-room-no-trust", text::dont_trust(), false)
                            .when(busy, |el| el.cursor_default())
                            .on_click(cx.listener(|this, _, _, cx| this.start_new_room(false, cx))),
                    )
                    .child(
                        button(theme, "new-room-trust", text::trust_folder(), true)
                            .when(busy, |el| el.cursor_default())
                            .on_click(cx.listener(|this, _, _, cx| this.start_new_room(true, cx))),
                    ),
            );

        let step = match dialog.step {
            Step::Refused => refused_step.into_any_element(),
            Step::Profile => profile_step.into_any_element(),
            Step::Trust => trust_step.into_any_element(),
        };

        let card = div()
            .w(px(s.sidebar_width * 1.8))
            .max_h_full()
            .p(px(s.pad + s.small))
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                el.shadow(vec![
                    gpui::BoxShadow::new(px(0.), px(theme.card.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(theme.card.shadow_blur)),
                ])
            })
            .text_size(px(s.text_label))
            .text_color(hsla(c.muted))
            // A click on the card is not a click outside it.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(text::title()),
            )
            .child(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .child(dialog.folder.display().to_string()),
            )
            .child(step);
        Some(
            div()
                .id("new-room-dialog")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p(px(s.pad))
                .bg(hsla(c.shadow))
                .track_focus(&self.new_room_focus)
                .on_key_down(
                    cx.listener(|this, event: &KeyDownEvent, _, cx| this.new_room_key(event, cx)),
                )
                // A click outside the card means Cancel.
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.cancel_new_room(cx)),
                )
                // Keep clicks and scrolls from reaching the window under the dialog.
                .occlude()
                .child(card)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_profile_step_advances_to_trust_and_never_trusts_on_a_key() {
        assert_eq!(transition(Step::Profile, "enter"), Transition::Advance);
        assert_eq!(transition(Step::Profile, "escape"), Transition::Cancel);
        assert_eq!(transition(Step::Profile, "up"), Transition::Move(-1));
        assert_eq!(transition(Step::Profile, "down"), Transition::Move(1));
        assert_eq!(transition(Step::Profile, "x"), Transition::None);
    }

    #[test]
    fn the_test_command_is_written_only_when_the_profile_does_not_already_set_it() {
        let mut own = Choice::new("own".to_owned(), &Source::Builtin, None);
        own.test_command = Some("make test".to_owned());
        let plain = Choice::new("plain".to_owned(), &Source::Builtin, None);
        let mut dialog = Dialog {
            folder: PathBuf::new(),
            choices: vec![plain, own],
            selected: "plain".to_owned(),
            step: Step::Profile,
            naming: None,
            tests: None,
            tests_focused: false,
            suggested_test: Some("cargo test"),
            has_room: false,
            error: None,
            busy: Busy::No,
        };
        assert_eq!(dialog.test_command().as_deref(), Some("cargo test"));
        dialog.tests = Some(LineInput::new("  "));
        assert_eq!(dialog.test_command(), None);

        dialog.tests = None;
        dialog.selected = "own".to_owned();
        assert_eq!(dialog.test_field().text(), "make test");
        assert_eq!(dialog.test_command(), None);
        dialog.tests = Some(LineInput::default());
        assert_eq!(dialog.test_command().as_deref(), Some(""));

        dialog.has_room = true;
        assert_eq!(dialog.test_command(), None);
    }

    #[test]
    fn a_refused_folder_offers_only_a_new_folder_or_cancel() {
        assert_eq!(transition(Step::Refused, "enter"), Transition::NewFolder);
        assert_eq!(transition(Step::Refused, "escape"), Transition::Cancel);
        assert_eq!(transition(Step::Refused, "down"), Transition::None);
    }

    #[test]
    fn the_trust_step_goes_back_on_escape_and_does_not_trust_on_enter() {
        assert_eq!(transition(Step::Trust, "escape"), Transition::Back);
        // Enter means "Don't trust": trust is only ever recorded by the button.
        assert_eq!(
            transition(Step::Trust, "enter"),
            Transition::Create { trust: false }
        );
        assert_eq!(transition(Step::Trust, "x"), Transition::None);
    }
}

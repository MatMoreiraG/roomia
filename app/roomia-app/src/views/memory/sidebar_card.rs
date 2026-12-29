use super::*;

impl RoomiaApp {
    /// The sidebar card's "Last note" mode: the title and summary of the newest note.
    pub(in crate::views) fn vault_preview_last_note(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let Some(note) = memory::newest_note(self.memory.notes()) else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(words::no_notes_yet())
                .into_any_element();
        };
        // Without a summary the card shows the body's line after the title: the body is read
        // for it like for the note view (one note, kept in the same cache).
        let summary = match note.note.summary() {
            Some(summary) => summary.to_owned(),
            None => match self.memory.body(&note.path) {
                BodyView::Loaded(loaded) => loaded
                    .note
                    .body
                    .lines()
                    .map(|line| line.trim().trim_start_matches('#').trim())
                    .find(|line| !line.is_empty() && *line != note_title(note))
                    .unwrap_or_default()
                    .to_owned(),
                BodyView::Reading => {
                    if let Some(request) = self.memory.request_body(&note.path) {
                        Self::load_note_body(request, cx);
                    }
                    String::new()
                }
                BodyView::Failed(_) => String::new(),
            },
        };
        div()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .child(
                div()
                    .flex_none()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(note_stem(note).to_owned()),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(summary),
            )
            .into_any_element()
    }
}

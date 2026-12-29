//! Controller slot of the Changes sub-tab. Its list of changed paths is not built yet, so it
//! shows an empty state; the feature fills in this struct and its render.

use super::*;

#[derive(Default)]
pub(super) struct ProjectChanges;

impl ProjectChanges {
    pub(super) fn render(&self, view: &ProjectView) -> Div {
        view.sub_empty(words::changes_empty())
    }
}

//! Controller slot of the Commits sub-tab. The commit history is not listed yet, so it shows an
//! empty state; the feature fills in this struct and its render.

use super::*;

#[derive(Default)]
pub(super) struct ProjectCommits;

impl ProjectCommits {
    pub(super) fn render(&self, view: &ProjectView) -> Div {
        view.sub_empty(words::commits_empty())
    }
}

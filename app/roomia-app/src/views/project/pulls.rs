//! Controller slot of the PRs sub-tab. The pull request list is not built yet, so it shows an
//! empty state; the feature fills in this struct and its render.

use super::*;

#[derive(Default)]
pub(super) struct ProjectPrs;

impl ProjectPrs {
    pub(super) fn render(&self, view: &ProjectView) -> Div {
        view.sub_empty(words::prs_empty())
    }
}

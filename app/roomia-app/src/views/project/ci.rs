//! Controller slot of the CI sub-tab. Its check runs are not read yet, so it shows an empty
//! state; the feature fills in this struct and its render.

use super::*;

#[derive(Default)]
pub(super) struct ProjectCi;

impl ProjectCi {
    pub(super) fn render(&self, view: &ProjectView) -> Div {
        view.sub_empty(words::ci_empty())
    }
}

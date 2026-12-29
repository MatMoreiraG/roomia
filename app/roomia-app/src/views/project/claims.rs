use super::*;

impl ProjectView {
    pub(super) fn room_dir(&self, root: &Path) -> PathBuf {
        self.room.clone().unwrap_or_else(|| root.join(".roomia"))
    }

    pub(super) fn load_claims(&mut self, file: String, line: usize, cx: &mut Context<Self>) {
        let ProjectSource::Workspace(root) = &self.source else {
            return;
        };
        let room = self.room_dir(root);
        let workspace = root.clone();
        let generation = self.claims.open(file.clone(), line);
        self.claims_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { line_claims::read(&room, &workspace, &file, line) })
                .await;
            this.update(cx, |view, cx| {
                if view.claims.finish(generation, result) {
                    view.claims_task = None;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    pub(super) fn clear_claims(&mut self, cx: &mut Context<Self>) {
        self.claims.clear();
        self.claims_task = None;
        cx.notify();
    }

    pub(in crate::views) fn select_preview_line(
        &mut self,
        line: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus(window, cx);
        let ProjectSource::Workspace(root) = &self.source else {
            return;
        };
        let Some(file) = self.preview.path().map(str::to_owned) else {
            return;
        };
        let room = self.room_dir(root);
        let workspace = root.clone();
        let generation = self.preview.claims.open(file.clone(), line);
        self.preview.claims_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { line_claims::read(&room, &workspace, &file, line) })
                .await;
            this.update(cx, |view, cx| {
                if view.preview.claims.finish(generation, result) {
                    view.preview.claims_task = None;
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    pub(in crate::views) fn clear_preview_claims(&mut self, cx: &mut Context<Self>) {
        self.preview.clear_claims();
        cx.notify();
    }
}

/// Bottom panel listing the claims that quote the clicked code line.
pub(in crate::views) fn render_claims_panel(
    claims: &LineClaimsState,
    theme: &Theme,
    code_font: &Font,
    id_prefix: &'static str,
    on_close: impl Fn(&mut ProjectView, &mut Window, &mut Context<ProjectView>) + 'static,
    cx: &mut Context<ProjectView>,
) -> Option<Div> {
    let (file, line) = claims.target()?;
    let s = &theme.sizes;
    let c = &theme.colors;
    let header = div()
        .flex_none()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(s.pad_small))
        .px(px(s.pad))
        .py(px(s.tiny))
        .border_b_1()
        .border_color(hsla(c.line_soft))
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .text_color(hsla(c.text))
                .child(line_claims::words::title(file, line)),
        )
        .child(
            div()
                .id((id_prefix, 0usize))
                .flex_none()
                .px(px(s.pad_small))
                .py(px(s.tiny))
                .rounded(px(theme.radii.row))
                .cursor_pointer()
                .text_color(hsla(c.muted))
                .hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
                .child(line_claims::words::close())
                .on_click(cx.listener(move |view, _, window, cx| on_close(view, window, cx))),
        );
    let body = div()
        .id((id_prefix, 1usize))
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .px(px(s.pad))
        .py(px(s.pad_small))
        .flex()
        .flex_col()
        .gap(px(s.pad_small));
    let body = match claims.load() {
        LineClaimsLoad::Loading => body.child(
            div()
                .text_color(hsla(c.muted))
                .child(line_claims::words::loading()),
        ),
        LineClaimsLoad::Failed(error) => body.child(
            div()
                .text_color(hsla(c.warn))
                .child(line_claims::words::failed(error)),
        ),
        LineClaimsLoad::Ready(snapshot) if snapshot.is_empty() => body.child(
            div()
                .text_color(hsla(c.muted))
                .child(line_claims::words::none()),
        ),
        LineClaimsLoad::Ready(snapshot) => body
            .children(
                snapshot
                    .claims
                    .iter()
                    .map(|claim| claim_item(claim, theme, code_font)),
            )
            .children(snapshot.unreadable.iter().map(|bad| {
                div()
                    .flex()
                    .items_start()
                    .gap(px(s.pad_small))
                    .p(px(s.pad_small))
                    .rounded(px(theme.radii.row))
                    .bg(hsla(c.bar))
                    .border_1()
                    .border_color(hsla(c.warn.fade(0.45)))
                    .child(pill(
                        theme,
                        line_claims::words::needs_look(),
                        c.warn,
                        c.warn.alpha(theme.opacity.pill_soft),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(hsla(c.warn))
                            .child(line_claims::words::unreadable(&bad.id, &bad.error)),
                    )
            })),
    };
    Some(
        div()
            .flex_none()
            .flex()
            .flex_col()
            .max_h(px(260.))
            .border_t_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.raised))
            .text_size(px(s.text_small))
            .line_height(px(s.text_small * 1.4))
            .text_color(hsla(c.text))
            .child(header)
            .child(body),
    )
}

fn claim_item(claim: &LineClaim, theme: &Theme, code_font: &Font) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    let badge = if claim.needs_look {
        pill(
            theme,
            line_claims::words::needs_look(),
            c.warn,
            c.warn.alpha(theme.opacity.pill_soft),
        )
    } else {
        pill(
            theme,
            line_claims::words::current(),
            c.good,
            c.good.alpha(theme.opacity.pill_soft),
        )
    };
    let meta: Vec<&str> = [
        Some(claim.id.as_str()),
        Some(claim.writer.as_str()),
        claim.job.as_deref(),
        Some(claim.created.as_str()),
    ]
    .into_iter()
    .flatten()
    .filter(|part| !part.is_empty())
    .collect();
    div()
        .flex()
        .flex_col()
        .gap(px(s.tiny))
        .p(px(s.pad_small))
        .rounded(px(theme.radii.row))
        .bg(hsla(c.bar))
        .border_1()
        .border_color(hsla(if claim.needs_look {
            c.warn.fade(0.45)
        } else {
            c.line_soft
        }))
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(s.pad_small))
                .child(badge)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(hsla(c.text))
                        .child(claim.text.clone()),
                ),
        )
        .when(!meta.is_empty(), |el| {
            el.child(div().text_color(hsla(c.faint)).child(meta.join(" · ")))
        })
        .children(
            claim
                .evidence
                .iter()
                .map(|evidence| evidence_item(evidence, theme, code_font)),
        )
}

fn evidence_item(evidence: &LineEvidence, theme: &Theme, code_font: &Font) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    match &evidence.status {
        EvidenceStatus::Current {
            file,
            line,
            end_line,
        } => div()
            .text_color(hsla(c.muted))
            .child(line_claims::place_range(
                file,
                *line,
                *end_line,
                evidence.symbol.as_deref(),
            )),
        EvidenceStatus::NeedsLook { reason } => div()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .child(
                div()
                    .text_color(hsla(c.warn))
                    .child(line_claims::words::needs_look_reason(reason)),
            )
            .child(
                div()
                    .text_color(hsla(c.faint))
                    .child(line_claims::quoted_from(evidence)),
            )
            .when(!evidence.excerpt.is_empty(), |el| {
                el.child(
                    div()
                        .px(px(s.pad_small))
                        .py(px(s.tiny))
                        .rounded(px(theme.radii.row))
                        .bg(hsla(c.base))
                        .border_1()
                        .border_color(hsla(c.line_soft))
                        .font(code_font.clone())
                        .text_color(hsla(c.muted))
                        .child(evidence.excerpt.clone()),
                )
            }),
    }
}

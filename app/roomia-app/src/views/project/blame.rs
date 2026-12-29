use super::*;

impl ProjectView {
    pub(super) fn start_blame(&mut self, cx: &mut Context<Self>) {
        let ProjectSource::Workspace(root) = &self.source else {
            return;
        };
        let Some((generation, request)) = prepare_blame(&mut self.listing, root) else {
            return;
        };
        let room = self.room_dir(root);
        let cancel = BlameCancel::new();
        let token = cancel.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { read_blame(&request, &room, &token) })
                .await;
            this.update(cx, |view, cx| {
                if view.listing.blame_gen() != generation {
                    return;
                }
                match result {
                    Ok(Some((map, attribution))) => {
                        if view.listing.blame_cached(generation, map) {
                            view.attribution = attribution;
                        }
                    }
                    Ok(None) => return,
                    Err(reason) => {
                        view.listing.blame_done(generation, Err(reason));
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.blame_work = Some(BlameWork {
            cancel,
            _task: task,
        });
    }

    pub(super) fn apply_blame(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Some(path) = self
            .theme
            .source_path
            .clone()
            .or_else(crate::theme::default_path)
        {
            let previous = self.blame_save.take();
            self.blame_save = Some(cx.background_executor().spawn(async move {
                if let Some(previous) = previous {
                    previous.await;
                }
                if let Err(error) = save_blame_preference(&path, on) {
                    eprintln!("theme: could not save layout.project_blame: {error}");
                }
            }));
        }
        self.blame_work = None;
        self.attribution.clear();
        if on {
            self.start_blame(cx);
        }
    }
}

pub(super) struct BlameWork {
    cancel: BlameCancel,
    _task: Task<()>,
}

impl Drop for BlameWork {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(super) struct CommitAttribution {
    pub(super) origin: Origin,
    agent: Option<String>,
}

pub(super) type BlameAttribution = HashMap<String, CommitAttribution>;

fn prepare_blame(listing: &mut ProjectTab, root: &Path) -> Option<(u64, BlameRequest)> {
    if !listing.blame_on() {
        return None;
    }
    let file = listing.file()?;
    let mut request = BlameRequest::new(root, file.path());
    if let OpenFile::TooLarge { shown_lines, .. } = file {
        request.lines = Some((1, *shown_lines));
    }
    Some((listing.start_blame()?, request))
}

fn read_blame(
    request: &BlameRequest,
    room: &Path,
    cancel: &BlameCancel,
) -> Result<Option<(BlameMap, BlameAttribution)>, String> {
    let (map, outcome) =
        blame_map(&GitBlame, request, cancel).map_err(|error| format!("{error:#}"))?;
    if outcome == BlameOutcome::Cancelled || cancel.is_cancelled() {
        return Ok(None);
    }
    let shas: Vec<_> = map
        .commits
        .values()
        .filter(|commit| !commit.is_uncommitted())
        .map(|commit| commit.sha.as_str())
        .collect();
    let mut attribution = HashMap::new();
    if !shas.is_empty() {
        let origins = Attributor::new(&request.repo)
            .and_then(|mut source| source.origins(&shas))
            .map_err(|error| words::could_not_attribute_commits(&format!("{error:#}")))?;
        let mut jobs = JobFactsCache::new(room);
        for (sha, origin) in origins {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let agent = origin_agent(&origin, &mut jobs);
            attribution.insert(sha, CommitAttribution { origin, agent });
        }
    }
    Ok(Some((map, attribution)))
}

fn save_blame_preference(path: &Path, on: bool) -> Result<(), String> {
    let mut file =
        roomia_core::settings::TomlFile::load(path).map_err(|error| format!("{error:#}"))?;
    file.set("layout.project_blame", toml_edit::Value::from(on), |text| {
        Theme::parse(text).map(drop)
    })
    .map_err(|error| format!("{error:?}"))
}

pub(super) fn blame_label(commit: &BlameCommit, attribution: Option<&CommitAttribution>) -> String {
    if commit.is_uncommitted() {
        return words::uncommitted().into();
    }
    let author = commit.author.trim();
    match attribution {
        Some(CommitAttribution {
            origin: Origin::Job { id, .. },
            agent: Some(agent),
        }) => {
            format!("{agent} · {id}")
        }
        Some(CommitAttribution {
            origin: Origin::Unmarked { .. },
            ..
        })
        | None
            if !author.is_empty() =>
        {
            author.into()
        }
        Some(attribution) => attribution.origin.label(),
        None => words::unknown_author().into(),
    }
}

const DAY: i64 = 24 * 60 * 60;

pub(super) fn relative_age(seconds: i64) -> String {
    /// Seconds in the unit, then its text for one and for many.
    type Unit = (i64, fn() -> &'static str, fn(i64) -> String);
    let units: [Unit; 5] = [
        (365 * DAY, words::age_year_one, words::age_year_many),
        (30 * DAY, words::age_month_one, words::age_month_many),
        (DAY, words::age_day_one, words::age_day_many),
        (3600, words::age_hour_one, words::age_hour_many),
        (60, words::age_minute_one, words::age_minute_many),
    ];
    for (length, one, many) in units {
        let count = seconds / length;
        if count > 0 {
            return if count == 1 {
                one().to_owned()
            } else {
                many(count)
            };
        }
    }
    words::age_just_now().into()
}

pub(super) fn origin_agent(origin: &Origin, jobs: &mut JobFactsCache) -> Option<String> {
    match origin {
        Origin::Job { id, agent, .. } => {
            let facts = jobs.get(id);
            facts.agent.or(facts.account).or_else(|| agent.clone())
        }
        Origin::Leader { account } => Some(account.clone()),
        Origin::OutsideAi { tool } => Some(tool.clone()),
        _ => None,
    }
}

pub(super) fn program(agent: &str) -> String {
    crate::state::room::program_of(&agent.to_ascii_lowercase()).to_owned()
}

impl CommitAttribution {
    pub(super) fn color(&self, theme: &Theme) -> crate::theme::Color {
        self.agent
            .as_deref()
            .map_or(theme.colors.faint, |agent| theme.tint(&program(agent)))
    }
}

pub(super) fn hunk_starts_at(hunk: &BlameHunk, line: u32) -> bool {
    hunk.final_line == line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blame_label_names_the_origin() {
        let mut commit = BlameCommit {
            sha: "abc".into(),
            author: " Outside Author ".into(),
            ..BlameCommit::default()
        };
        let mut attribution = CommitAttribution {
            origin: Origin::Job {
                id: "abc12".into(),
                mark: roomia_core::attribution::JobMark::Trailer,
                merge: false,
                merged_by: None,
                agent: None,
                model: None,
            },
            agent: Some("codex".into()),
        };
        assert_eq!(blame_label(&commit, Some(&attribution)), "codex · abc12");
        attribution.agent = None;
        assert_eq!(blame_label(&commit, Some(&attribution)), "Roomia job abc12");
        attribution.origin = Origin::Leader {
            account: "leader".into(),
        };
        assert_eq!(
            blame_label(&commit, Some(&attribution)),
            "Roomia leader (leader)"
        );
        attribution.origin = Origin::Unmarked {
            author: commit.author.clone(),
        };
        assert_eq!(blame_label(&commit, Some(&attribution)), "Outside Author");
        commit.sha = "0".repeat(40);
        assert_eq!(blame_label(&commit, None), "Uncommitted");
    }

    #[test]
    fn relative_blame_age_uses_whole_units() {
        assert_eq!(relative_age(-1), "just now");
        assert_eq!(relative_age(59), "just now");
        assert_eq!(relative_age(60), "1 minute ago");
        assert_eq!(relative_age(3600), "1 hour ago");
        assert_eq!(relative_age(2 * DAY + 17), "2 days ago");
        assert_eq!(relative_age(30 * DAY), "1 month ago");
        assert_eq!(relative_age(730 * DAY), "2 years ago");
    }

    #[test]
    fn gutter_uses_the_program_tint_for_agent_instances() {
        let theme = Theme::default();
        let mut attribution = CommitAttribution {
            origin: Origin::Leader {
                account: "codex2".into(),
            },
            agent: Some("codex2".into()),
        };
        assert_eq!(attribution.color(&theme), theme.tint("codex"));
        attribution.agent = None;
        assert_eq!(attribution.color(&theme), theme.colors.faint);
    }

    #[test]
    fn blame_heading_belongs_to_the_first_displayed_line_of_each_hunk() {
        let hunk = BlameHunk {
            sha: "abc".into(),
            orig_line: 1,
            final_line: 3,
            count: 2,
            filename: "file.txt".into(),
            previous: None,
        };
        assert!(!hunk_starts_at(&hunk, 1));
        assert!(hunk_starts_at(&hunk, 3));
        assert!(!hunk_starts_at(&hunk, 4));
        assert!(hunk_starts_at(
            &BlameHunk {
                final_line: 5,
                ..hunk
            },
            5
        ));
    }

    #[test]
    fn toggle_starts_blame_and_drops_the_cancelled_generation() {
        let workspace = tempfile::tempdir().unwrap();
        let mut listing = ProjectTab::new(false);
        listing.show_file(OpenFile::TooLarge {
            path: "file.txt".into(),
            bytes: 100,
            shown_lines: 2,
        });
        assert!(prepare_blame(&mut listing, workspace.path()).is_none());
        assert_eq!(listing.set_blame(true), Action::SetBlame(true));
        let (old, request) = prepare_blame(&mut listing, workspace.path()).unwrap();
        assert_eq!(request.repo, workspace.path());
        assert_eq!(request.path, Path::new("file.txt"));
        assert_eq!(request.lines, Some((1, 2)));
        assert!(matches!(listing.blame(), BlameState::Loading(_)));
        assert_eq!(listing.set_blame(false), Action::SetBlame(false));
        assert_eq!(listing.set_blame(true), Action::SetBlame(true));
        let (current, _) = prepare_blame(&mut listing, workspace.path()).unwrap();
        assert!(!listing.blame_cached(old, BlameMap::default()));
        assert!(!listing.blame_done(old, Err("stale error".into())));
        assert!(matches!(listing.blame(), BlameState::Loading(_)));
        assert!(listing.blame_cached(current, BlameMap::default()));
        assert!(matches!(listing.blame(), BlameState::Ready(_)));
    }

    #[test]
    fn saves_blame_in_the_existing_theme() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("theme.toml");
        fs::write(&path, "[layout]\nmemory_list_open = false\n").unwrap();
        for on in [true, false] {
            save_blame_preference(&path, on).unwrap();
            let theme = Theme::parse(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(theme.layout.project_blame, on);
            assert!(!theme.layout.memory_list_open);
        }
    }
}

use super::*;

// ---------------------------------------------------------------------------------------------
// Ingest
// ---------------------------------------------------------------------------------------------

/// The region name scaffold gives a generated section (`Imported by` → `imported-by`).
fn region_name(section: &str) -> String {
    section
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// `(heading, text after it)` for every `## ` section of `body`, outside fenced code.
pub(super) fn body_segments(body: &str) -> Vec<(String, String)> {
    let mut segments: Vec<(String, String)> = Vec::new();
    let mut fenced = false;
    for line in body.split_inclusive('\n') {
        if is_fence(line) {
            fenced = !fenced;
        }
        if !fenced && let Some(name) = line.trim_end().strip_prefix("## ") {
            segments.push((name.trim().to_owned(), String::new()));
            continue;
        }
        if let Some((_, text)) = segments.last_mut() {
            text.push_str(line);
        }
    }
    segments
}

/// The text of a note once the reply's prose is filed: properties stamped, prose sections from
/// the reply (an absent `Related` keeps the old one), generated regions and other sections with
/// regions (such as *From sessions*) kept, and other old sections (such as *Comments*) at the
/// end.
fn written_text(
    old: &str,
    kind: Kind,
    reply: &ReplyNote,
    account: &str,
    head: Option<&str>,
) -> String {
    let parsed = Note::parse(old);
    let mut front = parsed.frontmatter.clone().unwrap_or_default();
    let summary = reply.summary.as_deref().unwrap_or("").trim().to_owned();
    front.set("summary", Value::Text(summary.clone()));
    front.set("status", Value::Text("written".to_owned()));
    if let Some(head) = head {
        front.set("checked", Value::Text(head.to_owned()));
    }
    front.set("verified_by", Value::List(Vec::new()));
    let mut authors: Vec<String> = front
        .list("authors")
        .into_iter()
        .map(str::to_owned)
        .collect();
    if !authors.iter().any(|author| author == account) {
        authors.push(account.to_owned());
    }
    front.set("authors", Value::List(authors));

    let old_segments = body_segments(&parsed.body);
    let old_segment = |name: &str| {
        old_segments
            .iter()
            .find(|(heading, _)| heading.eq_ignore_ascii_case(name))
            .map(|(_, text)| text.trim_matches('\n').to_owned())
    };
    let schema = kind.sections();
    let known = |heading: &str| schema.iter().any(|s| s.name.eq_ignore_ascii_case(heading));
    let with_regions: Vec<&(String, String)> = old_segments
        .iter()
        .filter(|(heading, text)| !known(heading) && text.contains("<!-- roomia:gen"))
        .collect();
    let others: Vec<&(String, String)> = old_segments
        .iter()
        .filter(|(heading, text)| !known(heading) && !text.contains("<!-- roomia:gen"))
        .collect();

    let mut body = format!("{summary}\n");
    let push = |body: &mut String, heading: &str, text: &str| {
        let text = text.trim_matches('\n');
        if text.is_empty() {
            let _ = write!(body, "\n## {heading}\n\n");
        } else {
            let _ = write!(body, "\n## {heading}\n\n{text}\n");
        }
    };
    for section in schema {
        if section.name == RELATED {
            for (heading, text) in &with_regions {
                push(&mut body, heading, text);
            }
        }
        let text = if section.generated {
            old_segment(section.name).unwrap_or_else(|| {
                let name = region_name(section.name);
                format!("{}\n{}", begin_marker(&name), end_marker(&name))
            })
        } else {
            reply
                .sections
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(section.name))
                .map(|(_, text)| text.clone())
                .filter(|text| !text.trim().is_empty())
                .or_else(|| {
                    (section.name == RELATED)
                        .then(|| old_segment(RELATED))
                        .flatten()
                })
                .unwrap_or_default()
        };
        push(&mut body, section.name, &text);
    }
    if !schema.iter().any(|s| s.name == RELATED) {
        for (heading, text) in &with_regions {
            push(&mut body, heading, text);
        }
    }
    for (heading, text) in &others {
        push(&mut body, heading, text);
    }
    Note {
        frontmatter: Some(front),
        body,
    }
    .render()
}

const REJECTED_PREFIX: &str = "<!-- garden: ";

/// The note with one `<!-- garden: ... -->` line after its summary holding why the last reply
/// was not filed (a previous one is replaced).
fn rejected_text(old: &str, reasons: &[String], date: &str, account: &str) -> String {
    let parsed = Note::parse(old);
    let reasons = reasons.join("; ").replace("--", "-");
    let comment = format!("{REJECTED_PREFIX}not filed {date} ({account}): {reasons} -->\n");
    let mut body = String::new();
    let mut placed = false;
    for line in parsed.body.split_inclusive('\n') {
        if line.trim_start().starts_with(REJECTED_PREFIX) {
            continue;
        }
        body.push_str(line);
        if !placed && !line.trim().is_empty() {
            if !line.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(&comment);
            placed = true;
        }
    }
    if !placed {
        body.push_str(&comment);
    }
    Note {
        frontmatter: parsed.frontmatter,
        body,
    }
    .render()
}

/// Who wrote a reply.
#[derive(Clone, Copy, Debug)]
pub struct GardenAuthor<'a> {
    /// The account, as `authors` and the commit author record it.
    pub account: &'a str,
    pub job: Option<&'a str>,
}

/// What one call of a chunked refresh returned: the reply and who wrote it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GardenReply {
    pub text: String,
    pub account: String,
    pub job: Option<String>,
}

/// A note that was not filed, and why.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rejection {
    pub note: String,
    pub reasons: Vec<String>,
}

/// What [`Vault::garden_ingest`] did with a reply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ingested {
    /// Notes filed as `written`, by vault path.
    pub filed: Vec<String>,
    /// Notes left as they were.
    pub rejected: Vec<Rejection>,
    /// Concept stubs moved to the trash by a verdict.
    pub removed: Vec<String>,
    /// `(stub, note)` pairs: the stub's name became an alias of the note.
    pub aliased: Vec<(String, String)>,
    /// Reply blocks whose title is in no batch item.
    pub stray: Vec<String>,
    /// Steps after the commit that failed (linking, the queue).
    pub warnings: Vec<String>,
}

impl Ingested {
    /// The notes a retry should ask for again.
    pub fn failed(&self) -> Vec<String> {
        self.rejected
            .iter()
            .map(|rejection| rejection.note.clone())
            .collect()
    }
}

/// What one reply does to one batch item.
pub(super) enum Outcome {
    File,
    Reject(Vec<String>),
    Remove,
    Alias(String),
}

/// Decides every batch item's outcome from a parsed reply; the reply's texts are checked with
/// `inventory` and `probe`. `notes` are the vault's `(path, text)` for alias targets.
pub(super) fn judge_reply(
    batch: &Batch,
    reply: &Reply,
    inventory: &Inventory,
    probe: &dyn Fn(&str) -> bool,
    notes: &[(String, String)],
) -> (Vec<(BatchItem, Outcome)>, Vec<String>) {
    let mut stray = Vec::new();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut outcomes: BTreeMap<String, Outcome> = BTreeMap::new();
    for note in &reply.notes {
        let Some(item) = batch.item(&note.title) else {
            stray.push(note.title.clone());
            continue;
        };
        if !taken.insert(item.note.clone()) {
            continue;
        }
        let reasons = validate(item, note, inventory, probe);
        let outcome = if reasons.is_empty() {
            Outcome::File
        } else {
            Outcome::Reject(reasons)
        };
        outcomes.insert(item.note.clone(), outcome);
    }
    for verdict in &reply.verdicts {
        let Some(item) = batch.item(&verdict.title) else {
            stray.push(verdict.title.clone());
            continue;
        };
        if !taken.insert(item.note.clone()) {
            continue;
        }
        let outcome = if item.kind != Kind::Concept {
            Outcome::Reject(vec!["a verdict is only for concept notes".to_owned()])
        } else {
            match &verdict.verdict {
                Verdict::NotAConcept => Outcome::Remove,
                Verdict::AliasOf(target) => match find_note(notes, target, &item.note) {
                    Some(path) => Outcome::Alias(path),
                    None => Outcome::Reject(vec![format!("alias-of names no note: {target}")]),
                },
            }
        };
        outcomes.insert(item.note.clone(), outcome);
    }
    let judged = batch
        .items
        .iter()
        .map(|item| {
            let outcome = outcomes
                .remove(&item.note)
                .unwrap_or_else(|| Outcome::Reject(vec!["missing from the reply".to_owned()]));
            (item.clone(), outcome)
        })
        .collect();
    (judged, stray)
}

/// The vault path of the code-written note named `name` (its file name or an alias), not
/// `except`.
fn find_note(notes: &[(String, String)], name: &str, except: &str) -> Option<String> {
    let wanted = fold_title(name);
    let mut found = notes.iter().filter(|(rel, text)| {
        if rel == except || rel.starts_with(&format!("{USER_FOLDER}/")) {
            return false;
        }
        let note = Note::parse(text);
        !note.belongs_to_user()
            && (fold_title(stem(rel)) == wanted
                || note
                    .aliases()
                    .iter()
                    .any(|alias| fold_title(alias) == wanted))
    });
    let first = found.next()?;
    found.next().is_none().then(|| first.0.clone())
}

/// `alias` and the stub's own aliases added to the note's `aliases`.
fn add_aliases(text: &str, aliases: &[&str]) -> String {
    let mut note = Note::parse(text);
    let front = note.frontmatter.get_or_insert_with(Default::default);
    let mut list: Vec<String> = front
        .list("aliases")
        .into_iter()
        .map(str::to_owned)
        .collect();
    for alias in aliases {
        if !list.iter().any(|known| known.eq_ignore_ascii_case(alias)) {
            list.push((*alias).to_owned());
        }
    }
    front.set("aliases", Value::List(list));
    note.render()
}

impl Vault {
    /// `git grep -F -q NAME` in the workspace: the fallback for names the inventory misses.
    fn in_workspace(&self, name: &str) -> bool {
        project_git(&self.workspace)
            .args(["grep", "-F", "-q", "--", name])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Files a gardener's reply for `batch` (see the module docs) and commits it as the author's
    /// account with the `Roomia-Kind: garden` trailer, then links the filed notes and takes
    /// them off the queue.
    pub fn garden_ingest(
        &self,
        batch: &Batch,
        reply: &str,
        by: &GardenAuthor<'_>,
        inventory: &Inventory,
    ) -> Result<Ingested> {
        let _lock = self.lock()?;
        self.audit_locked(None, None)?;
        let parsed = parse_reply(reply);
        let notes = self.note_texts();
        let probe = |name: &str| self.in_workspace(name);
        let (judged, stray) = judge_reply(batch, &parsed, inventory, &probe, &notes);
        let head = self.project_head();
        let date = Local::now().format("%Y-%m-%d").to_string();
        let mut done = Ingested {
            stray,
            ..Ingested::default()
        };
        let mut paths: Vec<String> = Vec::new();
        let mut linked: Vec<String> = Vec::new();
        for (item, outcome) in judged {
            let file = self.root.join(&item.note);
            let Ok(old) = fs::read_to_string(&file) else {
                done.rejected.push(Rejection {
                    note: item.note.clone(),
                    reasons: vec!["the note is gone".to_owned()],
                });
                continue;
            };
            match outcome {
                Outcome::File => {
                    let reply_note = parsed
                        .notes
                        .iter()
                        .find(|note| batch.item(&note.title).is_some_and(|i| i.note == item.note))
                        .expect("a filed note has its reply");
                    let text = super::coverage::redact_secrets(&written_text(
                        &old,
                        item.kind,
                        reply_note,
                        by.account,
                        head.as_deref(),
                    ));
                    atomic_write(&file, text.as_bytes())?;
                    paths.push(item.note.clone());
                    linked.push(item.note.clone());
                    done.filed.push(item.note.clone());
                }
                Outcome::Reject(reasons) => {
                    let text = rejected_text(&old, &reasons, &date, by.account);
                    if text != old {
                        atomic_write(&file, text.as_bytes())?;
                        paths.push(item.note.clone());
                    }
                    done.rejected.push(Rejection {
                        note: item.note.clone(),
                        reasons,
                    });
                }
                Outcome::Remove | Outcome::Alias(_) => {
                    if let Outcome::Alias(target) = &outcome {
                        let target_file = self.root.join(target);
                        let target_text = fs::read_to_string(&target_file)
                            .with_context(|| format!("could not read {target}"))?;
                        let stub = Note::parse(&old);
                        let mut aliases = vec![item.title.as_str()];
                        aliases.extend(stub.aliases());
                        atomic_write(&target_file, add_aliases(&target_text, &aliases).as_bytes())?;
                        paths.push(target.clone());
                        linked.push(target.clone());
                        done.aliased.push((item.note.clone(), target.clone()));
                    }
                    let trash = self.root.join(".trash");
                    fs::create_dir_all(&trash)?;
                    let name = write_numbered(&trash, stem(&item.note), old.as_bytes())?;
                    fs::remove_file(&file)?;
                    paths.push(item.note.clone());
                    paths.push(format!(".trash/{name}"));
                    done.removed.push(item.note.clone());
                }
            }
        }
        if !paths.is_empty() {
            paths.sort();
            paths.dedup();
            let author =
                if done.filed.is_empty() && done.aliased.is_empty() && done.removed.is_empty() {
                    CODE_WRITER
                } else {
                    by.account
                };
            let mut message = format!("Garden {}", batch.id);
            if let Some(job) = by.job {
                let _ = write!(message, " (job {job})");
            }
            self.commit_paths_kind(
                author,
                &message,
                &paths.iter().map(String::as_str).collect::<Vec<_>>(),
                Some("garden"),
            )?;
        }
        if !linked.is_empty()
            && let Err(error) = self.link_locked(Some(&linked), true)
        {
            done.warnings.push(format!("linking failed: {error:#}"));
        }
        let finished: BTreeSet<&str> = done
            .filed
            .iter()
            .chain(&done.removed)
            .map(String::as_str)
            .collect();
        if let Err(error) = unqueue(self.room_dir(), &finished) {
            done.warnings
                .push(format!("the queue was not updated: {error:#}"));
        }
        Ok(done)
    }

    /// Refreshes the one `batch` item when its diff is larger than [`DIFF_LINES`] (see
    /// [`Self::refresh_chunks`]): one read-only call per chunk, each within the limit, applied
    /// to the note in order, then written and committed once. `call` gets the packet of each
    /// chunk and returns its reply and author. A reply that fails validation leaves the note as
    /// it was, with the reasons, and is reported in [`Ingested::rejected`].
    pub fn garden_refresh(
        &self,
        batch: &Batch,
        inventory: &Inventory,
        call: &mut dyn FnMut(&str) -> Result<GardenReply>,
    ) -> Result<Ingested> {
        let item = batch
            .items
            .first()
            .context("a refresh batch asks for no note")?;
        let chunks = self.refresh_chunks(item)?;
        if chunks.is_empty() {
            return Ok(Ingested::default());
        }
        let _lock = self.lock()?;
        self.audit_locked(None, None)?;
        let file = self.root.join(&item.note);
        let old = fs::read_to_string(&file)
            .with_context(|| format!("could not read the note {}", item.note))?;
        let total = chunks.len();
        let mut text = old;
        let mut account = String::new();
        let mut job: Option<String> = None;
        let date = Local::now().format("%Y-%m-%d").to_string();
        let mut done = Ingested::default();
        for (index, chunk) in chunks.iter().enumerate() {
            let packet = self.chunk_packet(item, inventory, &text, chunk, index + 1, total)?;
            let reply = call(&packet)?;
            account = reply.account;
            job = reply.job;
            let parsed = parse_reply(&reply.text);
            let probe = |name: &str| self.in_workspace(name);
            let (judged, _stray) = judge_reply(batch, &parsed, inventory, &probe, &[]);
            let outcome = judged
                .into_iter()
                .next()
                .map(|(_, outcome)| outcome)
                .unwrap_or(Outcome::Reject(vec!["missing from the reply".to_owned()]));
            let reasons = match outcome {
                Outcome::File => None,
                Outcome::Reject(reasons) => Some(reasons),
                Outcome::Remove | Outcome::Alias(_) => {
                    Some(vec!["a verdict is only for concept notes".to_owned()])
                }
            };
            if let Some(reasons) = reasons {
                let rejected = rejected_text(&text, &reasons, &date, &account);
                atomic_write(&file, rejected.as_bytes())?;
                self.commit_paths_kind(
                    &account,
                    &format!("Garden {}", batch.id),
                    &[item.note.as_str()],
                    Some("garden"),
                )?;
                done.rejected.push(Rejection {
                    note: item.note.clone(),
                    reasons,
                });
                return Ok(done);
            }
            let reply_note = parsed
                .notes
                .iter()
                .find(|note| batch.item(&note.title).is_some_and(|i| i.note == item.note))
                .expect("a filed note has its reply");
            let head = if index + 1 == total {
                self.project_head()
            } else {
                None
            };
            text = super::coverage::redact_secrets(&written_text(
                &text,
                item.kind,
                reply_note,
                &account,
                head.as_deref(),
            ));
        }
        atomic_write(&file, text.as_bytes())?;
        let mut message = format!("Garden {}", batch.id);
        if let Some(job) = job.as_deref() {
            let _ = write!(message, " (job {job})");
        }
        self.commit_paths_kind(&account, &message, &[item.note.as_str()], Some("garden"))?;
        let linked = vec![item.note.clone()];
        done.filed.push(item.note.clone());
        if let Err(error) = self.link_locked(Some(&linked), true) {
            done.warnings.push(format!("linking failed: {error:#}"));
        }
        let finished: BTreeSet<&str> = done.filed.iter().map(String::as_str).collect();
        if let Err(error) = unqueue(self.room_dir(), &finished) {
            done.warnings
                .push(format!("the queue was not updated: {error:#}"));
        }
        Ok(done)
    }
}

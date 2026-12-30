//! Meeting spending (plan row M25): token totals per speaker from
//! [`Meeting::events`] and [`Meeting::turns`]. A call whose reading was never recorded shows as
//! unavailable; nothing is estimated.

use std::{cell::RefCell, collections::HashSet, sync::Arc};

use chrono::{DateTime, Utc};
use gpui::{Div, FontWeight, ParentElement, Styled, div, prelude::FluentBuilder, px};
use roomia_core::{
    adapter::Usage,
    meeting::{
        Meeting, Speaker, Turn,
        events::{Event, EventKind},
        usage::{MeetingUsage, Spending},
    },
};

use super::super::{hsla, widgets::Icon, widgets::icon};
use crate::{state::memory::thousands, theme::Theme};

const MAX_USAGE_CACHE_ENTRIES: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
struct EventSig {
    sequence: u64,
    id: String,
}

impl EventSig {
    fn of(event: &Event) -> Self {
        Self {
            sequence: event.sequence,
            id: event.id.clone(),
        }
    }

    fn matches(&self, event: &Event) -> bool {
        self.sequence == event.sequence && self.id == event.id
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TurnSig {
    n: u32,
    speaker: Speaker,
    job: Option<String>,
}

impl TurnSig {
    fn of(turn: &Turn) -> Self {
        Self {
            n: turn.n,
            speaker: turn.speaker,
            job: turn.job.clone(),
        }
    }

    fn matches(&self, turn: &Turn) -> bool {
        self.n == turn.n && self.speaker == turn.speaker && self.job == turn.job
    }
}

#[derive(Clone, Debug)]
struct CachedUsage {
    id: String,
    created: DateTime<Utc>,
    guest_seats: Vec<u8>,
    event_count: usize,
    first_event: Option<EventSig>,
    last_event: Option<EventSig>,
    turn_count: usize,
    first_turn: Option<TurnSig>,
    last_turn: Option<TurnSig>,
    base: MeetingUsage,
    usage_jobs: HashSet<String>,
    turn_only_jobs: HashSet<String>,
    spoke_speakers: Vec<Speaker>,
    finalized: Arc<MeetingUsage>,
}

impl CachedUsage {
    fn same_identity(&self, meeting: &Meeting) -> bool {
        self.id == meeting.id()
            && self.created == meeting.created()
            && self.guest_seats.len() == meeting.setup().guests.len()
            && self
                .guest_seats
                .iter()
                .zip(&meeting.setup().guests)
                .all(|(seat, guest)| *seat == guest.seat)
    }

    fn exact_match(&self, meeting: &Meeting) -> bool {
        let events = meeting.events();
        let turns = meeting.turns();
        self.event_count == events.len()
            && self.turn_count == turns.len()
            && sig_matches(&self.first_event, events.first(), EventSig::matches)
            && sig_matches(&self.last_event, events.last(), EventSig::matches)
            && sig_matches(&self.first_turn, turns.first(), TurnSig::matches)
            && sig_matches(&self.last_turn, turns.last(), TurnSig::matches)
    }

    fn can_extend(&self, meeting: &Meeting) -> bool {
        let events = meeting.events();
        let turns = meeting.turns();
        if events.len() < self.event_count || turns.len() < self.turn_count {
            return false;
        }
        if self.event_count > 0 {
            let first_ok = self
                .first_event
                .as_ref()
                .zip(events.first())
                .is_some_and(|(sig, ev)| sig.matches(ev));
            let last_ok = self
                .last_event
                .as_ref()
                .zip(events.get(self.event_count - 1))
                .is_some_and(|(sig, ev)| sig.matches(ev));
            if !first_ok || !last_ok {
                return false;
            }
        }
        if self.turn_count > 0 {
            let first_ok = self
                .first_turn
                .as_ref()
                .zip(turns.first())
                .is_some_and(|(sig, turn)| sig.matches(turn));
            let last_ok = self
                .last_turn
                .as_ref()
                .zip(turns.get(self.turn_count - 1))
                .is_some_and(|(sig, turn)| sig.matches(turn));
            if !first_ok || !last_ok {
                return false;
            }
        }
        // Only extend incrementally when no new usage event retroactively fills a turn-only job
        // or introduces an unseen participant that would need to sort before turn-only speakers.
        for event in &events[self.event_count..] {
            if let EventKind::Usage { speaker, job, .. } = &event.kind {
                if job
                    .as_deref()
                    .is_some_and(|job| self.turn_only_jobs.contains(job))
                {
                    return false;
                }
                if self.base.of(*speaker).is_none() {
                    return false;
                }
            }
        }
        true
    }

    fn build(meeting: &Meeting) -> (Self, usize) {
        let events = meeting.events();
        let turns = meeting.turns();
        let guest_seats: Vec<u8> = meeting.setup().guests.iter().map(|g| g.seat).collect();

        let mut base = MeetingUsage {
            participants: Vec::with_capacity(1 + guest_seats.len()),
            total: Spending::default(),
        };
        entry_mut(&mut base, Speaker::Leader);
        for &seat in &guest_seats {
            entry_mut(&mut base, Speaker::Guest(seat));
        }

        let mut usage_jobs = HashSet::new();
        for event in events {
            if let EventKind::Usage {
                speaker,
                job,
                tokens,
            } = &event.kind
            {
                record_spending(entry_mut(&mut base, *speaker), *tokens);
                record_spending(&mut base.total, *tokens);
                if let Some(job) = job.as_deref() {
                    usage_jobs.insert(job.to_owned());
                }
            }
        }

        let mut turn_only_jobs = HashSet::new();
        let mut spoke_speakers = Vec::new();
        for turn in turns {
            if matches!(turn.speaker, Speaker::Leader | Speaker::Guest(_)) {
                if !spoke_speakers.contains(&turn.speaker) {
                    spoke_speakers.push(turn.speaker);
                }
                if let Some(job) = turn.job.as_deref()
                    && !usage_jobs.contains(job)
                    && turn_only_jobs.insert(job.to_owned())
                {
                    record_spending(entry_mut(&mut base, turn.speaker), None);
                    record_spending(&mut base.total, None);
                }
            }
        }

        let finalized = Arc::new(finalize_usage(&base, &spoke_speakers));
        let scanned = events.len() + turns.len();
        (
            Self {
                id: meeting.id().to_owned(),
                created: meeting.created(),
                guest_seats,
                event_count: events.len(),
                first_event: events.first().map(EventSig::of),
                last_event: events.last().map(EventSig::of),
                turn_count: turns.len(),
                first_turn: turns.first().map(TurnSig::of),
                last_turn: turns.last().map(TurnSig::of),
                base,
                usage_jobs,
                turn_only_jobs,
                spoke_speakers,
                finalized,
            },
            scanned,
        )
    }

    fn extend(&mut self, meeting: &Meeting) -> usize {
        let events = meeting.events();
        let turns = meeting.turns();
        let new_events = &events[self.event_count..];
        let new_turns = &turns[self.turn_count..];

        for event in new_events {
            if let EventKind::Usage {
                speaker,
                job,
                tokens,
            } = &event.kind
            {
                record_spending(entry_mut(&mut self.base, *speaker), *tokens);
                record_spending(&mut self.base.total, *tokens);
                if let Some(job) = job.as_deref() {
                    self.usage_jobs.insert(job.to_owned());
                }
            }
        }

        for turn in new_turns {
            if matches!(turn.speaker, Speaker::Leader | Speaker::Guest(_)) {
                if !self.spoke_speakers.contains(&turn.speaker) {
                    self.spoke_speakers.push(turn.speaker);
                }
                if let Some(job) = turn.job.as_deref()
                    && !self.usage_jobs.contains(job)
                    && self.turn_only_jobs.insert(job.to_owned())
                {
                    record_spending(entry_mut(&mut self.base, turn.speaker), None);
                    record_spending(&mut self.base.total, None);
                }
            }
        }

        self.event_count = events.len();
        self.first_event = events.first().map(EventSig::of);
        self.last_event = events.last().map(EventSig::of);
        self.turn_count = turns.len();
        self.first_turn = turns.first().map(TurnSig::of);
        self.last_turn = turns.last().map(TurnSig::of);
        self.finalized = Arc::new(finalize_usage(&self.base, &self.spoke_speakers));
        new_events.len() + new_turns.len()
    }
}

fn sig_matches<S, T>(sig: &Option<S>, item: Option<&T>, eq: impl Fn(&S, &T) -> bool) -> bool {
    match (sig, item) {
        (None, None) => true,
        (Some(sig), Some(item)) => eq(sig, item),
        _ => false,
    }
}

fn entry_mut(usage: &mut MeetingUsage, speaker: Speaker) -> &mut Spending {
    let found = usage
        .participants
        .iter()
        .position(|(participant, _)| *participant == speaker);
    let index = found.unwrap_or_else(|| {
        usage.participants.push((speaker, Spending::default()));
        usage.participants.len() - 1
    });
    &mut usage.participants[index].1
}

fn record_spending(spending: &mut Spending, tokens: Option<Usage>) {
    match tokens {
        Some(tokens) => {
            let total = spending.known.get_or_insert_default();
            total.input_tokens = total.input_tokens.saturating_add(tokens.input_tokens);
            total.cached_tokens = total.cached_tokens.saturating_add(tokens.cached_tokens);
            total.output_tokens = total.output_tokens.saturating_add(tokens.output_tokens);
        }
        None => spending.unavailable += 1,
    }
}

fn finalize_usage(base: &MeetingUsage, spoke_speakers: &[Speaker]) -> MeetingUsage {
    let mut usage = base.clone();
    // Turns without a job still show that a participant spoke, so it spent something.
    for &speaker in spoke_speakers {
        if *entry_mut(&mut usage, speaker) == Spending::default() {
            record_spending(entry_mut(&mut usage, speaker), None);
            record_spending(&mut usage.total, None);
        }
    }
    usage
}

#[derive(Default)]
struct UsageCache {
    entries: Vec<CachedUsage>,
}

impl UsageCache {
    fn get_or_update(&mut self, meeting: &Meeting) -> (Arc<MeetingUsage>, usize) {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|entry| entry.same_identity(meeting))
        {
            let mut entry = self.entries.remove(pos);
            let scanned = if entry.exact_match(meeting) {
                0
            } else if entry.can_extend(meeting) {
                entry.extend(meeting)
            } else {
                let (rebuilt, scanned) = CachedUsage::build(meeting);
                entry = rebuilt;
                scanned
            };
            let usage = Arc::clone(&entry.finalized);
            self.entries.push(entry);
            return (usage, scanned);
        }
        let (entry, scanned) = CachedUsage::build(meeting);
        let usage = Arc::clone(&entry.finalized);
        if self.entries.len() >= MAX_USAGE_CACHE_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(entry);
        (usage, scanned)
    }
}

thread_local! {
    static USAGE_CACHE: RefCell<UsageCache> = RefCell::new(UsageCache::default());
}

/// Cached O(E + T) token usage for `meeting`, updating incrementally on appends and matching
/// [`Meeting::token_usage`].
pub(super) fn usage(meeting: &Meeting) -> Arc<MeetingUsage> {
    USAGE_CACHE.with(|cache| cache.borrow_mut().get_or_update(meeting).0)
}

/// The spending card of a meeting: one row per participant, then the total.
pub(super) fn block(theme: &Theme, meeting: &Meeting) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    let usage = usage(meeting);

    let mut card = div()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(2.))
        .p(px(s.pad))
        .rounded(px(9.))
        .bg(hsla(c.quiet))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.))
                .pb(px(4.))
                .child(icon(Icon::Token, 14., c.teal))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(13.))
                        .text_color(hsla(c.text))
                        .child(words::title()),
                ),
        );

    for (speaker, spending) in &usage.participants {
        let (name, detail) = participant(meeting, *speaker);
        card = card.child(row(theme, name, detail, spending));
    }

    card.child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad))
            .mt(px(4.))
            .pt(px(6.))
            .border_t_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(13.))
                    .text_color(hsla(c.text))
                    .child(words::total()),
            )
            .child(reading(theme, &usage.total)),
    )
}

fn row(theme: &Theme, name: String, detail: Option<String>, spending: &Spending) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(s.pad))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.))
                .min_w_0()
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(hsla(c.text))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(name),
                )
                .when_some(detail, |el, detail| {
                    el.child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(hsla(c.faint))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(detail),
                    )
                }),
        )
        .child(reading(theme, spending))
}

/// The right side of a spending row: the known sum, with the unread calls named, or
/// "Unavailable" when no call has a reading. `Spending::default` is a real zero.
fn reading(theme: &Theme, spending: &Spending) -> Div {
    let c = &theme.colors;
    let (text, color) = match (spending.known, spending.unavailable) {
        (Some(usage), 0) => (tokens(usage), c.text),
        (Some(usage), unavailable) => (
            format!(
                "{} · {}",
                tokens(usage),
                words::unavailable_count(unavailable)
            ),
            c.text,
        ),
        (None, 0) => (tokens(Usage::default()), c.muted),
        (None, _) => (words::unavailable().to_owned(), c.warn),
    };
    div()
        .flex_none()
        .text_size(px(13.))
        .text_color(hsla(color))
        .child(text)
}

fn tokens(usage: Usage) -> String {
    let total = usage.input_tokens.saturating_add(usage.output_tokens);
    let count = thousands(total);
    if total == 1 {
        words::token(&count)
    } else {
        words::tokens(&count)
    }
}

/// The display name of a speaker and, for a guest, its role.
fn participant(meeting: &Meeting, speaker: Speaker) -> (String, Option<String>) {
    match speaker {
        Speaker::Leader => (
            meeting
                .leader()
                .map_or_else(|| words::leader().to_owned(), |seat| seat.account.clone()),
            None,
        ),
        Speaker::Guest(n) => match meeting.setup().guests.iter().find(|g| g.seat == n) {
            Some(guest) => (guest.runs_on.account.clone(), Some(guest.role.clone())),
            None => (words::guest(n), None),
        },
        Speaker::Person => (words::person().to_owned(), None),
        Speaker::Roomia => (words::roomia().to_owned(), None),
    }
}

mod words {
    use roomia_i18n::t;

    pub fn title() -> &'static str {
        t("meeting.spending_title", "Spending")
    }
    pub fn total() -> &'static str {
        t("meeting.spending_total", "Total")
    }
    pub fn leader() -> &'static str {
        t("meeting.spending_leader", "Leader")
    }
    pub fn person() -> &'static str {
        t("meeting.spending_person", "Person")
    }
    pub fn roomia() -> &'static str {
        t("meeting.spending_roomia", "Roomia")
    }
    pub fn guest(n: u8) -> String {
        t("meeting.spending_guest", "Guest {n}").replace("{n}", &n.to_string())
    }
    pub fn token(count: &str) -> String {
        t("meeting.spending_token_one", "{count} token").replace("{count}", count)
    }
    pub fn tokens(count: &str) -> String {
        t("meeting.spending_tokens_many", "{count} tokens").replace("{count}", count)
    }
    pub fn unavailable() -> &'static str {
        t("meeting.spending_unavailable", "Unavailable")
    }
    pub fn unavailable_count(count: usize) -> String {
        t("meeting.spending_unavailable_count", "{count} unavailable")
            .replace("{count}", &count.to_string())
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::meeting::{Actor, Guest, NewTurn, Seat, Setup, TurnKind};

    use super::*;

    fn seat(account: &str) -> Seat {
        Seat {
            account: account.into(),
            model: None,
            effort: None,
        }
    }

    fn guest(number: u8) -> Guest {
        Guest {
            seat: number,
            runs_on: seat("codex"),
            role: format!("Role {number}"),
            instructions: String::new(),
            can_edit: false,
        }
    }

    fn sample_usage(input: u64) -> Usage {
        Usage {
            input_tokens: input,
            cached_tokens: input / 2,
            output_tokens: 10,
        }
    }

    #[test]
    fn long_meeting_spending_matches_core_and_updates_incrementally() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        let base_time = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let created = Meeting::create(room, "Scale", "Spending cache", base_time).unwrap();
        let id = created.id().to_owned();

        let (meeting, ()) = Meeting::update(room, &id, base_time, |m| {
            m.set_leader(seat("claude"))?;
            m.set_setup(Setup {
                guests: vec![guest(1), guest(2), guest(3)],
                ..Setup::default()
            })?;
            m.start(Actor::Person, base_time)?;

            let mut t = base_time;
            for round in 1..=600u32 {
                if round > 1 {
                    m.open_round(Actor::Leader, round, t)?;
                }
                t += TimeDelta::seconds(1);
                let l_job = format!("jl-{round}");
                m.speak(
                    &format!("r{round}-l"),
                    NewTurn {
                        speaker: Speaker::Leader,
                        kind: TurnKind::Message,
                        text: format!("Leader {round}"),
                        job: Some(l_job.clone()),
                        edited: false,
                    },
                    t,
                )?;
                m.add_event(
                    &format!("r{round}-lu"),
                    EventKind::Usage {
                        speaker: Speaker::Leader,
                        job: Some(l_job),
                        tokens: Some(sample_usage(100)),
                    },
                    t,
                )?;

                for g in 1..=3u8 {
                    t += TimeDelta::seconds(1);
                    let job = if g == 3 {
                        None
                    } else {
                        Some(format!("jg{g}-{round}"))
                    };
                    m.speak(
                        &format!("r{round}-g{g}"),
                        NewTurn {
                            speaker: Speaker::Guest(g),
                            kind: TurnKind::Message,
                            text: format!("Guest {g} in {round}"),
                            job: job.clone(),
                            edited: false,
                        },
                        t,
                    )?;
                    if g == 1 {
                        m.add_event(
                            &format!("r{round}-g1u"),
                            EventKind::Usage {
                                speaker: Speaker::Guest(1),
                                job,
                                tokens: if round % 10 == 0 {
                                    None
                                } else {
                                    Some(sample_usage(50))
                                },
                            },
                            t,
                        )?;
                    }
                    // Guest 2 has job-bearing turns with no usage event; Guest 3 has jobless turns.
                }
            }
            Ok(())
        })
        .unwrap();

        assert!(meeting.events().len() >= 3_600);
        assert_eq!(meeting.turns().len(), 2_400);

        let mut cache = UsageCache::default();
        let (first, scanned_first) = cache.get_or_update(&meeting);
        assert_eq!(
            scanned_first,
            meeting.events().len() + meeting.turns().len()
        );
        assert_eq!(*first, meeting.token_usage());

        // Second lookup on the unchanged meeting scans nothing.
        let (second, scanned_second) = cache.get_or_update(&meeting);
        assert_eq!(scanned_second, 0);
        assert_eq!(*second, *first);

        // Appending a new round + usage updates incrementally, scanning only the new delta.
        let later = base_time + TimeDelta::seconds(10_000);
        let (updated, ()) = Meeting::update(room, &id, later, |m| {
            m.open_round(Actor::Leader, 601, later)?;
            m.speak(
                "r601-l",
                NewTurn {
                    speaker: Speaker::Leader,
                    kind: TurnKind::Message,
                    text: "Leader 601".into(),
                    job: Some("jl-601".into()),
                    edited: false,
                },
                later,
            )?;
            m.add_event(
                "r601-lu",
                EventKind::Usage {
                    speaker: Speaker::Leader,
                    job: Some("jl-601".into()),
                    tokens: Some(sample_usage(200)),
                },
                later,
            )?;
            Ok(())
        })
        .unwrap();

        let (after_append, scanned_append) = cache.get_or_update(&updated);
        assert_eq!(scanned_append, 3); // 2 new events + 1 new turn
        assert_eq!(*after_append, updated.token_usage());

        // A retroactive usage event for a previously turn-only job falls back to an exact rebuild.
        let later2 = later + TimeDelta::seconds(5);
        let (retro, ()) = Meeting::update(room, &id, later2, |m| {
            m.add_event(
                "retro-g2",
                EventKind::Usage {
                    speaker: Speaker::Guest(2),
                    job: Some("jg2-1".into()),
                    tokens: Some(sample_usage(75)),
                },
                later2,
            )?;
            Ok(())
        })
        .unwrap();

        let (after_retro, scanned_retro) = cache.get_or_update(&retro);
        assert_eq!(scanned_retro, retro.events().len() + retro.turns().len());
        assert_eq!(*after_retro, retro.token_usage());
    }
}

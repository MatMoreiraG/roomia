//! Read-only projection of Roomia's room view for the plugin host API.

use anyhow::Result;
use chrono::{DateTime, Utc};
use roomia_core::{
    jobs::Status,
    quota::Reading,
    room::Room as CoreRoom,
    view::{JobView, Mode, Options, RoomView},
};

#[derive(Debug, PartialEq, Eq)]
pub struct Room {
    pub name: String,
    pub chairs_busy: u8,
    pub chairs_total: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Job {
    pub id: String,
    pub agent: String,
    pub status: String,
    pub started_ms: u64,
    pub finished_ms: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Quota {
    pub account: String,
    pub window: String,
    pub used_percent: u8,
}

pub struct Snapshot {
    pub room: Room,
    pub jobs: Vec<Job>,
    pub quotas: Vec<Quota>,
}

impl Snapshot {
    pub fn read(room: &CoreRoom, limit: u16) -> Result<Self> {
        let now = Utc::now();
        let view = RoomView::build(
            room,
            &Options {
                mode: Mode::ReadOnly,
                now,
                progress_bytes: 0,
            },
        )?;
        let mut jobs = if limit == 0 {
            Vec::new()
        } else {
            roomia_core::view::job_history(room, now)?
        };
        jobs.sort_by(|a, b| b.started.cmp(&a.started).then_with(|| a.id.cmp(&b.id)));
        Ok(Self {
            room: Room {
                name: view.project,
                chairs_busy: count(view.chairs.busy),
                chairs_total: count(view.chairs.total),
            },
            jobs: jobs.into_iter().take(usize::from(limit)).map(job).collect(),
            quotas: view
                .quotas
                .into_iter()
                .flat_map(|quota| {
                    quota.quota.windows.into_iter().filter_map(move |window| {
                        Some(Quota {
                            account: quota.account.clone(),
                            window: window.name,
                            used_percent: percent(window.used)?,
                        })
                    })
                })
                .collect(),
        })
    }
}

fn count(value: usize) -> u8 {
    u8::try_from(value).unwrap_or(u8::MAX)
}

fn millis(time: DateTime<Utc>) -> u64 {
    u64::try_from(time.timestamp_millis()).unwrap_or_default()
}

fn job(job: JobView) -> Job {
    let status = match job.status {
        Status::Queued => "queued",
        Status::Running => "running",
        Status::Waiting => "waiting",
        Status::Handoff => "handoff",
        Status::Merging => "merging",
        Status::Done => "done",
        Status::Failed => "failed",
        Status::Timeout => "timeout",
        Status::LimitHit => "limit_hit",
        Status::Blocked => "blocked",
        Status::StoppedAtLimit => "stopped_at_limit",
    };
    Job {
        id: job.id,
        agent: job.agent,
        status: status.into(),
        started_ms: millis(job.started),
        finished_ms: job.finished.map(millis),
    }
}

fn percent(reading: Reading) -> Option<u8> {
    let used = match reading {
        Reading::Exact(used) | Reading::Estimate(used) | Reading::Range(_, used) => used,
        Reading::Limited => 100.0,
        Reading::Unknown => return None,
    };
    used.is_finite()
        .then(|| used.round().clamp(0.0, 100.0) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_projection_reads_core_and_omits_unavailable_percentages() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = CoreRoom::init(temp.path().join("test-room"))?;
        let jobs = room.path().join("jobs");
        std::fs::create_dir_all(&jobs)?;
        let record = serde_json::json!({
            "id": "abcde",
            "agent": "codex",
            "pid": 0,
            "status": "done",
            "started": "2026-12-12T10:04:00Z",
            "finished": "2026-12-12T10:05:00Z",
            "task": "private task text /private/workspace",
        });
        std::fs::write(jobs.join("abcde.json"), serde_json::to_vec(&record)?)?;
        let snapshot = Snapshot::read(&room, 1)?;
        assert!(snapshot.room.chairs_total > 0);
        assert_eq!(snapshot.room.chairs_busy, 0);
        let [job] = snapshot.jobs.as_slice() else {
            panic!("expected one job")
        };
        assert_eq!(
            (&*job.id, &*job.agent, &*job.status),
            ("abcde", "codex", "done")
        );
        assert_eq!(job.finished_ms.unwrap() - job.started_ms, 60_000);
        assert!(!format!("{job:?}").contains("private"));
        assert!(Snapshot::read(&room, 0)?.jobs.is_empty());
        assert_eq!(percent(Reading::Unknown), None);
        assert_eq!(percent(Reading::Range(10.0, 14.6)), Some(15));
        assert_eq!(percent(Reading::Limited), Some(100));
        Ok(())
    }
}

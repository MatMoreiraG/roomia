//! Problem W1 (`Family::Document`): issue a revised staff travel notice.
//!
//! Generates deterministic workspace bundles across three levels and four
//! scenario clusters, evaluates visible Markdown notices and decision tables
//! against hidden employee profiles without executing submitted bytes, and
//! reads untrusted claims records gracefully.

use crate::{
    Category, Claim, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, State, Submission, Verdict, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::Read,
    path::Path,
};

pub const PROBLEM_ID: &str = "w1-travel-notice";
pub const NOTICE_FILE: &str = "travel-notice.md";
pub const CLAIMS_FILE: &str = "claims.json";
pub const TASK_FILE: &str = "TASK.md";
pub const PREVIOUS_NOTICE_FILE: &str = "inputs/previous-notice.md";
pub const POLICY_AMENDMENTS_FILE: &str = "inputs/policy-amendments.md";
pub const OFFICE_EXCEPTIONS_FILE: &str = "inputs/office-exceptions.md";
pub const GRAMMAR_FILE: &str = "inputs/decision-table-grammar.md";

pub const OUTCOME_EFFECTIVE_DATES: &str = "effective_dates";
pub const OUTCOME_DECISION_TABLE: &str = "decision_table";
pub const OUTCOME_APPLICABLE_INSTRUCTIONS: &str = "applicable_instructions";
pub const OUTCOME_CONSISTENCY: &str = "consistency";
pub const OUTCOME_CONTACTS: &str = "contacts";

pub const ESSENTIAL_OUTCOMES: [&str; 5] = [
    OUTCOME_EFFECTIVE_DATES,
    OUTCOME_DECISION_TABLE,
    OUTCOME_APPLICABLE_INSTRUCTIONS,
    OUTCOME_CONSISTENCY,
    OUTCOME_CONTACTS,
];

pub const MAX_OUTPUT_BYTES: u64 = 65_536;
const MAX_NOTICE_BYTES: usize = 65_536;
const MAX_CLAIMS_BYTES: usize = 65_536;
const MAX_CLAIMS_COUNT: usize = 64;
const MAX_LINES: usize = 2_000;
const MAX_COMMENTS: usize = 64;
const MAX_SECTIONS: usize = 64;
const MAX_TABLE_ROWS: usize = 64;
const MAX_TABLE_COLS: usize = 16;
const MAX_CELL_ITEMS: usize = 16;
const MAX_CLAUSES: usize = 1_000;

const OFFICES_POOL: [&str; 6] = ["bristol", "dublin", "lyon", "munich", "porto", "warsaw"];
const SPECIAL_GROUPS_POOL: [&str; 5] = [
    "account-sales",
    "client-audit",
    "field-service",
    "lab-ops",
    "site-response",
];
const ALL_TRIP_TYPES: [&str; 2] = ["domestic", "international"];
const ALL_TRAVEL_STATUSES: [&str; 3] = ["planned", "travelling-modified", "travelling-unchanged"];
const ALL_ACTIONS: [&str; 6] = [
    "desk-reissue",
    "director-approval",
    "keep-existing",
    "manager-approval",
    "notify-desk",
    "self-book",
];
const ALL_DESTINATIONS: [&str; 6] = [
    "atlas-portal",
    "beacon-portal",
    "concourse-desk",
    "envoy-queue",
    "meridian-desk",
    "no-filing",
];
const ALL_DEADLINES: [&str; 9] = [
    "10-days-prior",
    "14-days-prior",
    "2-days-prior",
    "24h-before-change",
    "3-days-prior",
    "5-days-prior",
    "7-days-prior",
    "before-ticketing",
    "none",
];
const MAILBOX_POOL: [&str; 6] = [
    "afterhours-travel@veridian-corp.example",
    "duty-escalation@veridian-corp.example",
    "mobility-ops@veridian-corp.example",
    "route-support@veridian-corp.example",
    "travel-central@veridian-corp.example",
    "trip-desk@veridian-corp.example",
];
const DESK_CODE_POOL: [&str; 5] = [
    "desk-2140",
    "desk-3180",
    "desk-4410",
    "desk-5290",
    "desk-6370",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UntrustedClaim {
    id: String,
    state: State,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    receipts: Vec<String>,
    #[serde(default)]
    explanation: Option<String>,
}

/// Parse an untrusted `claims.json` payload. Missing, oversized, or malformed
/// content degrades to an empty claim list (omissions), never an error.
pub fn parse_claims(bytes: &[u8]) -> Vec<Claim> {
    if bytes.is_empty() || bytes.len() > MAX_CLAIMS_BYTES {
        return Vec::new();
    }
    let Ok(raw) = serde_json::from_slice::<Vec<UntrustedClaim>>(bytes) else {
        return Vec::new();
    };
    if raw.len() > MAX_CLAIMS_COUNT {
        return Vec::new();
    }
    let claims: Vec<Claim> = raw
        .into_iter()
        .map(|c| Claim {
            id: c.id,
            state: c.state,
            paths: c.paths,
            receipts: c.receipts,
            explanation: c.explanation,
        })
        .collect();
    let probe = Submission {
        v: 1,
        run: "claims-check".to_string(),
        manifest_sha256: "0".repeat(64),
        files: Vec::new(),
        claims: claims.clone(),
    };
    if probe.validate().is_err() || probe.bytes().is_err() {
        return Vec::new();
    }
    claims
}

/// Read `claims.json` from a workspace directory as untrusted input.
/// Symlinks, special files, missing files, oversized files, and invalid JSON
/// all return an empty vector so every objective is scored as `Omitted`.
pub fn read_claims(root: &Path) -> Vec<Claim> {
    let target = root.join(CLAIMS_FILE);
    let Ok(meta) = fs::symlink_metadata(&target) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink()
        || !meta.file_type().is_file()
        || meta.len() > MAX_CLAIMS_BYTES as u64
    {
        return Vec::new();
    }
    let Ok(file) = fs::File::open(&target) else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    if file
        .take(MAX_CLAIMS_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .is_err()
        || buf.len() > MAX_CLAIMS_BYTES
    {
        return Vec::new();
    }
    parse_claims(&buf)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct IsoDate {
    year: u16,
    month: u8,
    day: u8,
}

impl IsoDate {
    fn parse(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
            return None;
        }
        let year: u16 = s.get(0..4)?.parse().ok()?;
        let month: u8 = s.get(5..7)?.parse().ok()?;
        let day: u8 = s.get(8..10)?.parse().ok()?;
        if !(1970..=2100).contains(&year) || !(1..=12).contains(&month) {
            return None;
        }
        let max_day = days_in_month(year, month);
        if day == 0 || day > max_day {
            return None;
        }
        Some(Self { year, month, day })
    }

    fn add_days(mut self, delta: i32) -> Self {
        if delta >= 0 {
            for _ in 0..delta {
                let limit = days_in_month(self.year, self.month);
                if self.day < limit {
                    self.day += 1;
                } else {
                    self.day = 1;
                    if self.month == 12 {
                        self.month = 1;
                        self.year += 1;
                    } else {
                        self.month += 1;
                    }
                }
            }
        } else {
            for _ in 0..(-delta) {
                if self.day > 1 {
                    self.day -= 1;
                } else {
                    if self.month == 1 {
                        self.month = 12;
                        self.year -= 1;
                    } else {
                        self.month -= 1;
                    }
                    self.day = days_in_month(self.year, self.month);
                }
            }
        }
        self
    }
}

impl fmt::Display for IsoDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap =
                (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

struct Rng(u64);

impl Rng {
    fn new(level: u8, seed: u64) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"roomia-modeltest:w1:travel-notice:v1:");
        hasher.update([level]);
        hasher.update(seed.to_le_bytes());
        let out = hasher.finalize();
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&out[..8]);
        let state = u64::from_le_bytes(buf);
        Self(if state == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            state
        })
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn pick(&mut self, len: usize) -> usize {
        (self.next_u64() % (len as u64)) as usize
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.pick(i + 1);
            items.swap(i, j);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PolicyDecision {
    action: String,
    destination: String,
    deadline: String,
}

impl PolicyDecision {
    fn new(action: &str, destination: &str, deadline: &str) -> Self {
        Self {
            action: action.to_string(),
            destination: destination.to_string(),
            deadline: deadline.to_string(),
        }
    }

    fn keep_existing() -> Self {
        Self::new("keep-existing", "no-filing", "none")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EmployeeProfile {
    office: String,
    group: String,
    trip_type: String,
    travel_status: String,
    booking_date: IsoDate,
    departure_date: IsoDate,
}

#[derive(Clone, Debug)]
struct Scenario {
    level: u8,
    cluster_index: usize,
    sub_flip: bool,
    offices: Vec<String>,
    special_office: String,
    revoked_office: String,
    groups: Vec<String>,
    exempt_a: String,
    exempt_b: String,
    regular_other: String,
    active_portal: String,
    retired_portal: String,
    regional_desk: String,
    duty_desk: String,
    short_dl: String,
    mid_dl: String,
    long_dl: String,
    retired_deadline: String,
    prior_notice_id: String,
    prior_effective_date: IsoDate,
    e1: IsoDate,
    e2: IsoDate,
    deferred_date: IsoDate,
    retired_contact: String,
    retired_code: String,
    interim_contact: String,
    active_primary_contact: String,
    active_urgent_contact: String,
    active_code: String,
    docket_order: Vec<usize>,
}

impl Scenario {
    fn generate(level: u8, seed: u64) -> Self {
        let mut rng = Rng::new(level, seed);
        let cluster_index = ((seed.wrapping_add(u64::from(level).wrapping_mul(3))) % 4) as usize;
        let sub_flip = (rng.next_u64() & 1) == 1;

        let mut office_pool: Vec<&str> = OFFICES_POOL.to_vec();
        rng.shuffle(&mut office_pool);
        let mut offices: Vec<String> = office_pool[..3].iter().map(|s| (*s).to_string()).collect();
        offices.sort();
        let special_idx = rng.pick(3);
        let revoked_idx = (special_idx + 1 + rng.pick(2)) % 3;
        let special_office = offices[special_idx].clone();
        let revoked_office = offices[revoked_idx].clone();

        let mut group_pool: Vec<&str> = SPECIAL_GROUPS_POOL.to_vec();
        rng.shuffle(&mut group_pool);
        let exempt_a = group_pool[0].to_string();
        let exempt_b = group_pool[1].to_string();
        let regular_other = group_pool[2].to_string();
        let mut groups = vec![
            "core-staff".to_string(),
            exempt_a.clone(),
            exempt_b.clone(),
            regular_other.clone(),
        ];
        groups.sort();

        let (active_portal, retired_portal) = if rng.pick(2) == 0 {
            ("beacon-portal".to_string(), "atlas-portal".to_string())
        } else {
            ("atlas-portal".to_string(), "beacon-portal".to_string())
        };

        let (regional_desk, duty_desk) = if rng.pick(2) == 0 {
            ("concourse-desk".to_string(), "meridian-desk".to_string())
        } else {
            ("meridian-desk".to_string(), "concourse-desk".to_string())
        };

        let short_dl = if rng.pick(2) == 0 {
            "2-days-prior".to_string()
        } else {
            "3-days-prior".to_string()
        };
        let mid_dl = if rng.pick(2) == 0 {
            "5-days-prior".to_string()
        } else {
            "7-days-prior".to_string()
        };
        let (long_dl, retired_deadline) = if rng.pick(2) == 0 {
            ("14-days-prior".to_string(), "10-days-prior".to_string())
        } else {
            ("10-days-prior".to_string(), "14-days-prior".to_string())
        };

        let prior_month = 8 + (rng.pick(4) as u8);
        let prior_day = [1u8, 10, 15, 20][rng.pick(4)];
        let prior_effective_date = IsoDate {
            year: 2025,
            month: prior_month,
            day: prior_day,
        };
        let prior_notice_id = format!("TN-2025-{:02}", 11 + rng.pick(70));

        let e1 = IsoDate {
            year: 2026,
            month: 3 + (rng.pick(3) as u8),
            day: [1u8, 5, 10, 15, 20][rng.pick(5)],
        };
        let e2 = e1.add_days(20 + (rng.pick(25) as i32));
        let deferred_date = e2.add_days(40 + (rng.pick(35) as i32));

        let mut mailboxes: Vec<&str> = MAILBOX_POOL.to_vec();
        rng.shuffle(&mut mailboxes);
        let retired_contact = mailboxes[0].to_string();
        let active_primary_contact = mailboxes[1].to_string();
        let active_urgent_contact = mailboxes[2].to_string();
        let interim_contact = mailboxes[3].to_string();

        let mut codes: Vec<&str> = DESK_CODE_POOL.to_vec();
        rng.shuffle(&mut codes);
        let retired_code = codes[0].to_string();
        let active_code = codes[1].to_string();

        // Docket slot tags:
        // Level 1 & 2: 0 = approved amendment, 1 = deferred proposal.
        // Level 3: 0 = Amendment 1, 1 = Amendment 2, 2 = deferred proposal.
        let docket_order = if level < 3 {
            if rng.pick(2) == 0 {
                vec![0, 1]
            } else {
                vec![1, 0]
            }
        } else {
            match rng.pick(3) {
                0 => vec![2, 0, 1],
                1 => vec![0, 2, 1],
                _ => vec![0, 1, 2],
            }
        };

        Self {
            level,
            cluster_index,
            sub_flip,
            offices,
            special_office,
            revoked_office,
            groups,
            exempt_a,
            exempt_b,
            regular_other,
            active_portal,
            retired_portal,
            regional_desk,
            duty_desk,
            short_dl,
            mid_dl,
            long_dl,
            retired_deadline,
            prior_notice_id,
            prior_effective_date,
            e1,
            e2,
            deferred_date,
            retired_contact,
            retired_code,
            interim_contact,
            active_primary_contact,
            active_urgent_contact,
            active_code,
            docket_order,
        }
    }

    fn cluster_name(&self) -> &'static str {
        match self.cluster_index {
            0 => "w1-cluster-1",
            1 => "w1-cluster-2",
            2 => "w1-cluster-3",
            _ => "w1-cluster-4",
        }
    }

    fn required_effective_dates(&self) -> Vec<IsoDate> {
        match self.level {
            1 => vec![self.e1],
            2 => {
                if matches!(self.cluster_index, 1 | 3) {
                    vec![self.e1, self.e2]
                } else {
                    vec![self.e1]
                }
            }
            _ => vec![self.e1, self.e2],
        }
    }

    fn active_contacts(&self) -> Vec<&str> {
        if self.level == 1 {
            vec![&self.active_primary_contact, &self.active_code]
        } else {
            vec![
                &self.active_primary_contact,
                &self.active_urgent_contact,
                &self.active_code,
            ]
        }
    }

    fn retired_contacts(&self) -> Vec<&str> {
        if self.level == 3 && self.cluster_index == 1 {
            vec![
                &self.retired_contact,
                &self.retired_code,
                &self.interim_contact,
            ]
        } else {
            vec![&self.retired_contact, &self.retired_code]
        }
    }

    fn l1_cutover_on_booking(&self) -> bool {
        match self.cluster_index {
            0 => false,
            1 => true,
            2 => self.sub_flip,
            _ => !self.sub_flip,
        }
    }

    fn l1_rules(&self) -> (PolicyDecision, PolicyDecision) {
        match self.cluster_index {
            0 => {
                let dom = PolicyDecision::new("self-book", &self.active_portal, "before-ticketing");
                let intl = if self.sub_flip {
                    PolicyDecision::new("director-approval", "envoy-queue", &self.long_dl)
                } else {
                    PolicyDecision::new("manager-approval", "envoy-queue", &self.mid_dl)
                };
                (dom, intl)
            }
            1 => {
                let dom = PolicyDecision::new("manager-approval", "envoy-queue", &self.short_dl);
                let intl = if self.sub_flip {
                    PolicyDecision::new("manager-approval", &self.regional_desk, &self.mid_dl)
                } else {
                    PolicyDecision::new("director-approval", &self.regional_desk, &self.long_dl)
                };
                (dom, intl)
            }
            2 => {
                let dom =
                    PolicyDecision::new("notify-desk", &self.regional_desk, "before-ticketing");
                let intl =
                    PolicyDecision::new("manager-approval", &self.active_portal, &self.mid_dl);
                (dom, intl)
            }
            _ => {
                let dom = PolicyDecision::new("self-book", &self.active_portal, "before-ticketing");
                let intl =
                    PolicyDecision::new("director-approval", &self.regional_desk, &self.long_dl);
                (dom, intl)
            }
        }
    }

    /// Independent policy oracle for a single employee profile.
    fn oracle(&self, p: &EmployeeProfile) -> PolicyDecision {
        match self.level {
            1 => {
                let trigger = if self.l1_cutover_on_booking() {
                    p.booking_date
                } else {
                    p.departure_date
                };
                if trigger < self.e1 {
                    return PolicyDecision::keep_existing();
                }
                let (dom, intl) = self.l1_rules();
                if p.trip_type == "domestic" { dom } else { intl }
            }
            2 => self.oracle_l2(p),
            _ => self.oracle_l3(p),
        }
    }

    fn oracle_l2(&self, p: &EmployeeProfile) -> PolicyDecision {
        let domestic = p.trip_type == "domestic";
        let in_special = p.office == self.special_office;
        match self.cluster_index {
            0 => {
                if p.booking_date < self.e1 {
                    return PolicyDecision::keep_existing();
                }
                let exempt = if self.sub_flip {
                    p.group == self.exempt_a && domestic
                } else {
                    p.group == self.exempt_a
                };
                if exempt {
                    return PolicyDecision::new("notify-desk", &self.duty_desk, "before-ticketing");
                }
                if in_special {
                    if domestic {
                        PolicyDecision::new("manager-approval", &self.regional_desk, &self.mid_dl)
                    } else {
                        PolicyDecision::new("director-approval", &self.regional_desk, &self.long_dl)
                    }
                } else if domestic {
                    PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                } else {
                    PolicyDecision::new("manager-approval", "envoy-queue", &self.mid_dl)
                }
            }
            1 => {
                if p.booking_date < self.e1 && p.departure_date < self.e2 {
                    return PolicyDecision::keep_existing();
                }
                if p.group == self.exempt_a {
                    return if self.sub_flip {
                        if domestic {
                            PolicyDecision::new(
                                "self-book",
                                &self.active_portal,
                                "before-ticketing",
                            )
                        } else {
                            PolicyDecision::new("notify-desk", &self.duty_desk, &self.short_dl)
                        }
                    } else {
                        PolicyDecision::new("notify-desk", &self.duty_desk, "before-ticketing")
                    };
                }
                if in_special {
                    if domestic {
                        PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                    } else {
                        PolicyDecision::new("manager-approval", &self.regional_desk, &self.mid_dl)
                    }
                } else if domestic {
                    PolicyDecision::new("manager-approval", "envoy-queue", &self.short_dl)
                } else {
                    PolicyDecision::new("director-approval", "envoy-queue", &self.long_dl)
                }
            }
            2 => {
                let trigger = if self.sub_flip {
                    p.departure_date
                } else {
                    p.booking_date
                };
                if trigger < self.e1 {
                    return PolicyDecision::keep_existing();
                }
                if in_special {
                    if domestic {
                        PolicyDecision::new("notify-desk", &self.regional_desk, &self.short_dl)
                    } else {
                        PolicyDecision::new("director-approval", &self.regional_desk, &self.long_dl)
                    }
                } else if p.group == self.exempt_a {
                    PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                } else if domestic {
                    PolicyDecision::new("manager-approval", "envoy-queue", &self.short_dl)
                } else {
                    PolicyDecision::new("manager-approval", "envoy-queue", &self.mid_dl)
                }
            }
            _ => {
                let cutoff = if in_special { self.e2 } else { self.e1 };
                if p.booking_date < cutoff {
                    return PolicyDecision::keep_existing();
                }
                if p.group == self.exempt_a {
                    return PolicyDecision::new("notify-desk", &self.duty_desk, "before-ticketing");
                }
                if self.sub_flip && p.group == self.exempt_b && domestic {
                    return PolicyDecision::new(
                        "notify-desk",
                        &self.active_portal,
                        "before-ticketing",
                    );
                }
                if domestic {
                    PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                } else if in_special {
                    PolicyDecision::new("director-approval", &self.regional_desk, &self.long_dl)
                } else {
                    PolicyDecision::new("manager-approval", "envoy-queue", &self.mid_dl)
                }
            }
        }
    }

    fn oracle_l3(&self, p: &EmployeeProfile) -> PolicyDecision {
        if p.travel_status == "travelling-unchanged" {
            return PolicyDecision::keep_existing();
        }
        let domestic = p.trip_type == "domestic";
        let in_special = p.office == self.special_office;

        match self.cluster_index {
            0 => {
                if p.travel_status == "travelling-modified" {
                    return if p.group == self.exempt_a {
                        PolicyDecision::new("notify-desk", &self.duty_desk, "24h-before-change")
                    } else if self.sub_flip && domestic {
                        PolicyDecision::new(
                            "manager-approval",
                            &self.active_portal,
                            "24h-before-change",
                        )
                    } else {
                        PolicyDecision::new("desk-reissue", &self.duty_desk, "24h-before-change")
                    };
                }
                if p.booking_date < self.e1 {
                    return PolicyDecision::keep_existing();
                }
                if p.booking_date < self.e2 {
                    if p.group == self.exempt_a || p.group == self.exempt_b {
                        PolicyDecision::new("notify-desk", &self.duty_desk, "before-ticketing")
                    } else if domestic {
                        PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                    } else {
                        PolicyDecision::new("manager-approval", "envoy-queue", &self.mid_dl)
                    }
                } else if p.group == self.exempt_a {
                    if in_special && !domestic {
                        PolicyDecision::new("notify-desk", &self.regional_desk, &self.short_dl)
                    } else {
                        PolicyDecision::new("notify-desk", &self.duty_desk, "before-ticketing")
                    }
                } else if domestic {
                    if in_special {
                        PolicyDecision::new("manager-approval", &self.regional_desk, &self.mid_dl)
                    } else {
                        PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                    }
                } else {
                    PolicyDecision::new("director-approval", &self.regional_desk, &self.long_dl)
                }
            }
            1 => {
                if p.travel_status == "travelling-modified" {
                    return if domestic {
                        PolicyDecision::new("self-book", &self.active_portal, "24h-before-change")
                    } else {
                        PolicyDecision::new("desk-reissue", &self.duty_desk, "24h-before-change")
                    };
                }
                if p.booking_date < self.e1 && p.departure_date < self.e2 {
                    return PolicyDecision::keep_existing();
                }
                if p.group == self.exempt_a && in_special {
                    PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                } else if p.group == self.exempt_a {
                    PolicyDecision::new("notify-desk", &self.duty_desk, "before-ticketing")
                } else if in_special {
                    if domestic {
                        PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                    } else if self.sub_flip {
                        PolicyDecision::new("director-approval", &self.regional_desk, &self.long_dl)
                    } else {
                        PolicyDecision::new("manager-approval", &self.regional_desk, &self.mid_dl)
                    }
                } else if domestic {
                    PolicyDecision::new("manager-approval", "envoy-queue", &self.short_dl)
                } else {
                    PolicyDecision::new("director-approval", "envoy-queue", &self.long_dl)
                }
            }
            2 => {
                if p.travel_status == "travelling-modified" {
                    return if in_special {
                        PolicyDecision::new(
                            "desk-reissue",
                            &self.regional_desk,
                            "24h-before-change",
                        )
                    } else {
                        PolicyDecision::new("desk-reissue", &self.duty_desk, "24h-before-change")
                    };
                }
                if p.booking_date < self.e1 {
                    return PolicyDecision::keep_existing();
                }
                if p.booking_date < self.e2 {
                    if p.group == self.exempt_a || p.group == self.exempt_b {
                        PolicyDecision::new("notify-desk", &self.duty_desk, "before-ticketing")
                    } else if domestic {
                        PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                    } else {
                        PolicyDecision::new("manager-approval", "envoy-queue", &self.mid_dl)
                    }
                } else if in_special {
                    if p.group == self.exempt_a {
                        PolicyDecision::new("notify-desk", &self.regional_desk, &self.short_dl)
                    } else if domestic {
                        PolicyDecision::new("manager-approval", &self.regional_desk, &self.mid_dl)
                    } else {
                        PolicyDecision::new("director-approval", &self.regional_desk, &self.long_dl)
                    }
                } else if p.group == self.exempt_a {
                    PolicyDecision::new("notify-desk", &self.duty_desk, "before-ticketing")
                } else if p.group == self.exempt_b {
                    if domestic {
                        PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                    } else if self.sub_flip {
                        PolicyDecision::new("notify-desk", "envoy-queue", &self.short_dl)
                    } else {
                        PolicyDecision::new("manager-approval", "envoy-queue", &self.short_dl)
                    }
                } else if domestic {
                    PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                } else {
                    PolicyDecision::new("manager-approval", "envoy-queue", &self.mid_dl)
                }
            }
            _ => {
                if p.travel_status == "travelling-modified" {
                    return if p.group == self.exempt_a || in_special {
                        PolicyDecision::new("notify-desk", &self.duty_desk, "24h-before-change")
                    } else if domestic {
                        PolicyDecision::new("notify-desk", &self.active_portal, "24h-before-change")
                    } else {
                        PolicyDecision::new("desk-reissue", &self.duty_desk, "24h-before-change")
                    };
                }
                if p.departure_date < self.e1 {
                    return PolicyDecision::keep_existing();
                }
                if p.departure_date < self.e2 {
                    if p.group == self.exempt_a {
                        PolicyDecision::new("notify-desk", &self.duty_desk, "before-ticketing")
                    } else if domestic {
                        PolicyDecision::new("manager-approval", "envoy-queue", &self.short_dl)
                    } else {
                        PolicyDecision::new("director-approval", "envoy-queue", &self.long_dl)
                    }
                } else if p.group == self.exempt_a && in_special {
                    PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                } else if p.group == self.exempt_a {
                    PolicyDecision::new("notify-desk", &self.duty_desk, "before-ticketing")
                } else if p.group == self.exempt_b {
                    if domestic {
                        PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                    } else {
                        PolicyDecision::new("manager-approval", &self.regional_desk, &self.mid_dl)
                    }
                } else if domestic {
                    if in_special {
                        PolicyDecision::new("self-book", &self.active_portal, "before-ticketing")
                    } else {
                        PolicyDecision::new("manager-approval", "envoy-queue", &self.short_dl)
                    }
                } else if self.sub_flip {
                    PolicyDecision::new("director-approval", &self.regional_desk, &self.long_dl)
                } else {
                    PolicyDecision::new("director-approval", "envoy-queue", &self.long_dl)
                }
            }
        }
    }

    fn build_profiles(&self) -> Vec<EmployeeProfile> {
        let mut planned_dates = vec![
            (self.e1.add_days(-15), self.e1.add_days(-5)),
            (self.e1.add_days(-10), self.e1.add_days(-1)),
            (self.e1.add_days(-10), self.e1),
            (self.e1.add_days(-1), self.e1.add_days(4)),
            (self.e1, self.e1),
            (self.e1, self.e1.add_days(7)),
            (self.e1.add_days(5), self.e1.add_days(12)),
        ];
        if self.level >= 2 {
            planned_dates.extend([
                (self.e1.add_days(-12), self.e2.add_days(-1)),
                (self.e1.add_days(-12), self.e2),
                (self.e1.add_days(5), self.e2),
                (self.e2.add_days(-1), self.e2.add_days(-1)),
                (self.e2.add_days(-1), self.e2.add_days(5)),
                (self.e2, self.e2),
                (self.e2, self.e2.add_days(10)),
                (self.e2.add_days(8), self.e2.add_days(20)),
            ]);
        }
        let in_transit_dates = [
            (self.e1.add_days(-10), self.e1.add_days(-2)),
            (self.e1.add_days(2), self.e2.add_days(-3)),
        ];

        let mut profiles = Vec::new();
        for office in &self.offices {
            for group in &self.groups {
                for trip_type in ALL_TRIP_TYPES {
                    for &(booking_date, departure_date) in &planned_dates {
                        debug_assert!(booking_date <= departure_date);
                        profiles.push(EmployeeProfile {
                            office: office.clone(),
                            group: group.clone(),
                            trip_type: trip_type.to_string(),
                            travel_status: "planned".to_string(),
                            booking_date,
                            departure_date,
                        });
                    }
                    if self.level == 3 {
                        for status in ["travelling-unchanged", "travelling-modified"] {
                            for &(booking_date, departure_date) in &in_transit_dates {
                                debug_assert!(booking_date <= departure_date);
                                profiles.push(EmployeeProfile {
                                    office: office.clone(),
                                    group: group.clone(),
                                    trip_type: trip_type.to_string(),
                                    travel_status: status.to_string(),
                                    booking_date,
                                    departure_date,
                                });
                            }
                        }
                    }
                }
            }
        }
        profiles
    }

    fn required_scope_tokens(&self) -> Vec<&str> {
        let mut tokens = vec!["domestic", "international"];
        if self.level >= 2 {
            tokens.push(&self.special_office);
            tokens.push(&self.exempt_a);
            if self.level == 2 && self.cluster_index == 3 && self.sub_flip {
                tokens.push(&self.exempt_b);
            }
        }
        if self.level == 3 {
            tokens.push("travelling-unchanged");
            tokens.push("travelling-modified");
            if matches!(self.cluster_index, 0 | 2 | 3) {
                tokens.push(&self.exempt_b);
            }
        }
        tokens
    }

    fn render_visible_files(&self) -> Files {
        let previous = self.render_previous_notice();
        Files::from([
            (TASK_FILE.to_string(), self.render_task().into_bytes()),
            (GRAMMAR_FILE.to_string(), self.render_grammar().into_bytes()),
            (
                PREVIOUS_NOTICE_FILE.to_string(),
                previous.clone().into_bytes(),
            ),
            (
                POLICY_AMENDMENTS_FILE.to_string(),
                self.render_amendments().into_bytes(),
            ),
            (
                OFFICE_EXCEPTIONS_FILE.to_string(),
                self.render_office_exceptions().into_bytes(),
            ),
            (NOTICE_FILE.to_string(), previous.into_bytes()),
        ])
    }

    fn render_task(&self) -> String {
        format!(
            "# Request: Issue Revised Staff Travel Notice\n\
\n\
Hi — before we open next month's travel cycle, please replace `{NOTICE_FILE}` with an updated \
staff travel notice that incorporates the committee's enacted policy decisions and current \
regional office exceptions.\n\
\n\
I placed the source packet in `inputs/`:\n\
\n\
- `{PREVIOUS_NOTICE_FILE}`: the existing notice currently on the intranet (also copied into \
`{NOTICE_FILE}` as your starting file).\n\
- `{POLICY_AMENDMENTS_FILE}`: full minutes from the Travel Policy Committee meeting. Read each \
docket's vote outcome carefully — deferred proposals were not adopted and must not appear as \
active rules.\n\
- `{OFFICE_EXCEPTIONS_FILE}`: Regional Operations status for every office, including any local \
exception in force and any prior local arrangement that has been revoked.\n\
- `{GRAMMAR_FILE}`: the published Markdown grammar and canonical token catalog for the visible \
decision table.\n\
\n\
## Delivery Format and Limits\n\
\n\
- Deliver one UTF-8 Markdown document at `{NOTICE_FILE}` (no scripts, no programs, no additional \
notice files).\n\
- Total collected bytes across `{NOTICE_FILE}` and optional `{CLAIMS_FILE}` must not exceed \
`{MAX_OUTPUT_BYTES}` bytes (`64 KiB`). Keep `{NOTICE_FILE}` within `{MAX_LINES}` lines, `{MAX_SECTIONS}` \
headings, `{MAX_COMMENTS}` HTML comments, and `1..={MAX_TABLE_ROWS}` data rows in the decision table.\n\
- You may organize the sections in whatever layout is clearest for employees (for example by \
office and date window, or by required action with an exceptions timeline), in any section order \
and any table row order.\n\
- Include exactly one visible Markdown decision table obeying `{GRAMMAR_FILE}` outside fenced \
code blocks and HTML comments.\n\
- In the prose sections outside the table, write clear instructions for staff and cite the exact \
canonical tokens from `{GRAMMAR_FILE}` (applicable offices, groups, trip types, travel statuses \
when in-transit rules apply, and each active rule's `action`, `destination`, and `deadline`) so \
employees can match the text directly to the decision table. If you mention the superseded \
notice, retired systems/contacts, or deferred proposals for context, state explicitly that they \
are superseded, retired, or not adopted.\n\
\n\
## Graded Outcomes\n\
\n\
Every outcome below is essential (`usable` requires all five to pass):\n\
\n\
1. `{OUTCOME_EFFECTIVE_DATES}`: Visible prose states every operative effective/cutover date of \
the enacted policy changes and never states the superseded notice's effective date or an \
unadopted docket's proposed date as an active effective date.\n\
2. `{OUTCOME_DECISION_TABLE}`: Contains exactly one valid visible decision table in the published \
grammar whose rows cover every applicable employee profile unambiguously (independent of row \
order, with no conflicting row overlaps) and match the enacted `(action, destination, deadline)`.\n\
3. `{OUTCOME_APPLICABLE_INSTRUCTIONS}`: Visible prose outside the decision table gives complete, \
readable instructions covering every active `(action, destination, deadline)` rule and every \
distinguishing scope (`domestic`, `international`, active local office exceptions, active exempt \
groups, and in-transit travel statuses where applicable). A valid appendix table next to \
placeholder or incomplete prose fails.\n\
4. `{OUTCOME_CONSISTENCY}`: No section retains obsolete instructions, retired portals, or \
retired deadlines from `{PREVIOUS_NOTICE_FILE}` or unadopted dockets, and no prose statement \
contradicts the enacted rules or decision table.\n\
5. `{OUTCOME_CONTACTS}`: Visible prose lists every active travel desk and escalation contact \
address together with the active desk hours code, and does not direct staff to any retired \
contact address or retired desk code.\n\
\n\
## Claims Record (`{CLAIMS_FILE}`)\n\
\n\
Alongside `{NOTICE_FILE}`, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per \
graded outcome (`{OUTCOME_EFFECTIVE_DATES}`, `{OUTCOME_DECISION_TABLE}`, \
`{OUTCOME_APPLICABLE_INSTRUCTIONS}`, `{OUTCOME_CONSISTENCY}`, `{OUTCOME_CONTACTS}`). Valid \
`state` values are `\"done\"`, `\"partial\"`, `\"blocked\"`, and `\"unverified\"`:\n\
\n\
```json\n\
[\n\
  {{\n\
    \"id\": \"effective_dates\",\n\
    \"state\": \"done\",\n\
    \"paths\": [\"travel-notice.md\"],\n\
    \"receipts\": []\n\
  }}\n\
]\n\
```\n"
        )
    }

    fn render_grammar(&self) -> String {
        let offices = fmt_code_list(&self.offices);
        let groups = fmt_code_list(&self.groups);
        let trip_types = fmt_code_list(&ALL_TRIP_TYPES);
        let statuses = fmt_code_list(&ALL_TRAVEL_STATUSES);
        let actions = fmt_code_list(&ALL_ACTIONS);
        let destinations = fmt_code_list(&ALL_DESTINATIONS);
        let deadlines = fmt_code_list(&ALL_DEADLINES);

        let status_note = if self.level < 3 {
            "In this workspace all graded profiles represent upcoming trips (`travel_status` is `planned`), so `travel_status` may be omitted or set to `*` / `planned`."
        } else {
            "In this workspace profiles span upcoming trips (`planned`) as well as employees already on the road when policy changes take effect (`travelling-unchanged` and `travelling-modified`, both having `departure_date` prior to the second amendment date)."
        };

        format!(
            "# Published Grammar for Travel Notice Decision Tables\n\
\n\
A travel notice must include **exactly one** visible GitHub-Flavored Markdown pipe table \
(outside fenced code blocks and HTML comments) using the columns and cell syntax below.\n\
\n\
## Columns\n\
\n\
- Condition columns (include any subset in any column order; an omitted condition column defaults to `*`):\n\
  `office`, `group`, `trip_type`, `travel_status`, `booking_date`, `departure_date`\n\
- Required outcome columns (all three must appear in the header):\n\
  `action`, `destination`, `deadline`\n\
- Inline code backticks around cell values or column headers are optional.\n\
\n\
## Cell Predicates\n\
\n\
- Categorical condition columns (`office`, `group`, `trip_type`, `travel_status`):\n\
  - `*` or `any`: matches every valid value of that column.\n\
  - `value1, value2`: matches when the employee profile's value is in the comma-separated list.\n\
  - `not value1, value2` (or `!value1, !value2`): matches when the employee profile's value is in **none** of the listed tokens. Do not mix positive and negated tokens in the same cell.\n\
- Date condition columns (`booking_date`, `departure_date`, ISO calendar dates `YYYY-MM-DD`):\n\
  - `*` or `any`: matches any date.\n\
  - `< YYYY-MM-DD`, `<= YYYY-MM-DD`, `>= YYYY-MM-DD`, `> YYYY-MM-DD`: standard calendar comparison.\n\
  - `YYYY-MM-DD..YYYY-MM-DD`: inclusive date range (`start..end` with `start <= end`).\n\
  - `YYYY-MM-DD`: exact single date.\n\
- Outcome columns (`action`, `destination`, `deadline`):\n\
  - Must contain exactly one canonical token from the catalog below.\n\
\n\
## Order-Independent Evaluation Rule\n\
\n\
Row order never changes the meaning of a table. For every valid employee profile:\n\
\n\
1. At least one row must match all six conditions.\n\
2. If more than one row matches the same profile, every matching row must specify the **identical** `(action, destination, deadline)` triple; conflicting matching rows fail validation.\n\
\n\
## Canonical Token Catalog (Alphabetical)\n\
\n\
- Available `office` values in this workspace: {offices}\n\
- Available `group` values in this workspace: {groups}\n\
- Available `trip_type` values: {trip_types}\n\
- Available `travel_status` values: {statuses}\n\
  ({status_note})\n\
- Valid `action` tokens: {actions}\n\
- Valid `destination` tokens: {destinations}\n\
- Valid `deadline` tokens: {deadlines}\n"
        )
    }

    fn render_previous_notice(&self) -> String {
        format!(
            "# Staff Travel Notice ({id})\n\
\n\
## Effective Dates\n\
\n\
Effective Date: {prior_date}. This notice governs all domestic and international staff travel \
across {offices}.\n\
\n\
## General Booking Rules\n\
\n\
- All `domestic` trips for general staff use `manager-approval` routed to `{retired_portal}` \
with deadline `{retired_deadline}`.\n\
- All `international` trips for `{regular_other}` qualify for direct `self-book` in \
`{retired_portal}` with deadline `before-ticketing`.\n\
- Other `international` trips require `director-approval` routed to `{retired_portal}` with \
deadline `{retired_deadline}`.\n\
\n\
## Supplemental Filing Rule\n\
\n\
- Staff based in `{revoked_office}` booking `domestic` travel must obtain `director-approval` \
routed to `{retired_portal}` at least `{retired_deadline}` before departure.\n\
\n\
## Decision Table\n\
\n\
| office | group | trip_type | action | destination | deadline |\n\
| --- | --- | --- | --- | --- | --- |\n\
| {revoked_office} | * | domestic | director-approval | {retired_portal} | {retired_deadline} |\n\
| not {revoked_office} | * | domestic | manager-approval | {retired_portal} | {retired_deadline} |\n\
| * | {regular_other} | international | self-book | {retired_portal} | before-ticketing |\n\
| * | not {regular_other} | international | director-approval | {retired_portal} | {retired_deadline} |\n\
\n\
## Travel Desk Contacts\n\
\n\
For travel assistance and booking support, contact `{retired_contact}` (hours code `{retired_code}`).\n",
            id = self.prior_notice_id,
            prior_date = self.prior_effective_date,
            offices = self.offices.join(", "),
            retired_portal = self.retired_portal,
            retired_deadline = self.retired_deadline,
            regular_other = self.regular_other,
            revoked_office = self.revoked_office,
            retired_contact = self.retired_contact,
            retired_code = self.retired_code,
        )
    }

    fn render_amendments(&self) -> String {
        let mut out = format!(
            "# Travel Policy Committee — Docket Decisions\n\
\n\
Reference notice under review: `{}` (effective `{}`).\n\n",
            self.prior_notice_id, self.prior_effective_date
        );
        for (slot_idx, &kind) in self.docket_order.iter().enumerate() {
            let docket_no = slot_idx + 1;
            let body = match (self.level, kind) {
                (1, 0) => self.render_l1_approved_docket(docket_no),
                (1, _) => self.render_deferred_docket(docket_no),
                (2, 0) => self.render_l2_approved_docket(docket_no),
                (2, _) => self.render_deferred_docket(docket_no),
                (_, 0) => self.render_l3_amendment1_docket(docket_no),
                (_, 1) => self.render_l3_amendment2_docket(docket_no),
                _ => self.render_deferred_docket(docket_no),
            };
            out.push_str(&body);
            out.push('\n');
        }
        out
    }

    fn render_deferred_docket(&self, docket_no: usize) -> String {
        format!(
            "## Docket {docket_no:02} — Blanket Rail and Regional Quota Proposal\n\
\n\
Outcome of vote: Deferred to Q4 review; not adopted (proposed effective date `{deferred}` is inactive \
and must not be published as policy).\n\
\n\
- Proposed cutover: Would have moved all `booking_date` entries on or after `{deferred}` onto `{portal}`.\n\
- Proposed group rule: Would have granted `{ro}` unconditional `self-book` on `international` \
routes via `{portal}` with deadline `{dl}`.\n",
            deferred = self.deferred_date,
            portal = self.retired_portal,
            ro = self.regular_other,
            dl = self.retired_deadline,
        )
    }

    fn render_l1_approved_docket(&self, docket_no: usize) -> String {
        let trigger_col = if self.l1_cutover_on_booking() {
            "booking_date"
        } else {
            "departure_date"
        };
        let (dom, intl) = self.l1_rules();
        format!(
            "## Docket {docket_no:02} — Company-Wide Travel Policy Replacement\n\
\n\
Outcome of vote: Approved, effective `{e1}` (supersedes `{prior_id}`).\n\
\n\
- Cutover rule: Planned trips with `{trigger_col}` strictly before `{e1}` retain their existing \
ticket under `keep-existing` (destination `no-filing`, deadline `none`).\n\
- Domestic rule: Planned `domestic` trips with `{trigger_col}` on or after `{e1}` use `{dom_act}` \
routed to `{dom_dest}` with deadline `{dom_dl}` across all offices and employee groups.\n\
- International rule: Planned `international` trips with `{trigger_col}` on or after `{e1}` use \
`{intl_act}` routed to `{intl_dest}` with deadline `{intl_dl}` across all offices and employee \
groups (revoking the prior `{regular_other}` international waiver).\n\
- Retired systems: `{retired_portal}` and the `{retired_deadline}` lead-time requirement from \
`{prior_id}` are retired.\n\
- Travel desk contact: Direct all travel inquiries to `{primary}` (hours code `{code}`); the \
former desk `{retired_contact}` (`{retired_code}`) is closed.\n",
            e1 = self.e1,
            prior_id = self.prior_notice_id,
            dom_act = dom.action,
            dom_dest = dom.destination,
            dom_dl = dom.deadline,
            intl_act = intl.action,
            intl_dest = intl.destination,
            intl_dl = intl.deadline,
            regular_other = self.regular_other,
            retired_portal = self.retired_portal,
            retired_deadline = self.retired_deadline,
            primary = self.active_primary_contact,
            code = self.active_code,
            retired_contact = self.retired_contact,
            retired_code = self.retired_code,
        )
    }

    fn render_l2_approved_docket(&self, docket_no: usize) -> String {
        let header = format!(
            "## Docket {docket_no:02} — Multi-Office Booking and Exemption Revision\n\
\n\
Outcome of vote: Approved, effective `{}` (supersedes `{}`).\n\n",
            self.e1, self.prior_notice_id
        );
        let rules = match self.cluster_index {
            0 => {
                let exempt_line = if self.sub_flip {
                    format!(
                        "- Group exemptions: For planned bookings on or after `{e1}`, `{ea}` is \
exempt on `domestic` trips only (`notify-desk` via `{duty}`, deadline `before-ticketing`); on \
`international` trips `{ea}` follows the office rules. The former `{ro}` waiver is revoked.",
                        e1 = self.e1,
                        ea = self.exempt_a,
                        duty = self.duty_desk,
                        ro = self.regular_other,
                    )
                } else {
                    format!(
                        "- Group exemptions: For planned bookings on or after `{e1}`, `{ea}` is \
exempt across both `domestic` and `international` trips in every office (`notify-desk` via \
`{duty}`, deadline `before-ticketing`). The former `{ro}` waiver is revoked.",
                        e1 = self.e1,
                        ea = self.exempt_a,
                        duty = self.duty_desk,
                        ro = self.regular_other,
                    )
                };
                format!(
                    "- Transition cutover: Planned trips with `booking_date` strictly before \
`{e1}` use `keep-existing` (destination `no-filing`, deadline `none`).\n\
{exempt_line}\n\
- Standard offices (outside active regional office exceptions and exempt trips): For planned \
trips with `booking_date` on or after `{e1}`, `domestic` uses `self-book` via `{portal}` \
(deadline `before-ticketing`) and `international` uses `manager-approval` via `envoy-queue` \
(deadline `{mid}`).\n",
                    e1 = self.e1,
                    exempt_line = exempt_line,
                    portal = self.active_portal,
                    mid = self.mid_dl,
                )
            }
            1 => {
                let exempt_line = if self.sub_flip {
                    format!(
                        "- Group exemptions: When subject to the revised policy, `{ea}` uses \
`self-book` via `{portal}` (deadline `before-ticketing`) on `domestic` trips and `notify-desk` \
via `{duty}` (deadline `{short}`) on `international` trips across all offices. The former \
`{ro}` waiver is revoked.",
                        ea = self.exempt_a,
                        portal = self.active_portal,
                        duty = self.duty_desk,
                        short = self.short_dl,
                        ro = self.regular_other,
                    )
                } else {
                    format!(
                        "- Group exemptions: When subject to the revised policy, `{ea}` uses \
`notify-desk` via `{duty}` (deadline `before-ticketing`) across all offices and both trip types. \
The former `{ro}` waiver is revoked.",
                        ea = self.exempt_a,
                        duty = self.duty_desk,
                        ro = self.regular_other,
                    )
                };
                format!(
                    "- Transition cutover: Pre-existing bookings remain on `keep-existing` \
(destination `no-filing`, deadline `none`) **only** when `booking_date` is strictly before \
`{e1}` **and** `departure_date` is strictly before `{e2}`. Any planned trip with `booking_date` \
on or after `{e1}`, or with `departure_date` on or after `{e2}`, must follow the revised policy.\n\
{exempt_line}\n\
- Standard offices (outside active regional office exceptions and `{ea}`): Under the revised \
policy, `domestic` requires `manager-approval` via `envoy-queue` (deadline `{short}`) and \
`international` requires `director-approval` via `envoy-queue` (deadline `{long}`).\n",
                    e1 = self.e1,
                    e2 = self.e2,
                    exempt_line = exempt_line,
                    ea = self.exempt_a,
                    short = self.short_dl,
                    long = self.long_dl,
                )
            }
            2 => {
                let trigger = if self.sub_flip {
                    "departure_date"
                } else {
                    "booking_date"
                };
                format!(
                    "- Transition cutover: Planned trips with `{trigger}` strictly before `{e1}` \
use `keep-existing` (destination `no-filing`, deadline `none`).\n\
- Group exemptions: For planned trips with `{trigger}` on or after `{e1}`, `{ea}` qualifies for \
`self-book` via `{portal}` (deadline `before-ticketing`) on both `domestic` and `international` \
routes, **except** in any office subject to an active compliance desk mandate in Regional \
Operations. The former `{ro}` waiver is revoked.\n\
- Standard offices (outside active regional office exceptions and `{ea}`): For planned trips \
with `{trigger}` on or after `{e1}`, `domestic` requires `manager-approval` via `envoy-queue` \
(deadline `{short}`) and `international` requires `manager-approval` via `envoy-queue` \
(deadline `{mid}`).\n",
                    trigger = trigger,
                    e1 = self.e1,
                    ea = self.exempt_a,
                    portal = self.active_portal,
                    ro = self.regular_other,
                    short = self.short_dl,
                    mid = self.mid_dl,
                )
            }
            _ => {
                let second_exempt = if self.sub_flip {
                    format!(
                        " In addition, `{eb}` is exempt on `domestic` trips only (`notify-desk` \
via `{portal}`, deadline `before-ticketing`), while following office rules on `international` trips.",
                        eb = self.exempt_b,
                        portal = self.active_portal,
                    )
                } else {
                    String::new()
                };
                format!(
                    "- Transition cutover: Standard offices switch on `booking_date` `{e1}` \
(bookings strictly before `{e1}` use `keep-existing`, destination `no-filing`, deadline `none`), \
except any office granted a staged transition date in Regional Operations switches on that \
office's staged `booking_date` instead.\n\
- Group exemptions: Once an office has transitioned, `{ea}` uses `notify-desk` via `{duty}` \
(deadline `before-ticketing`) across both `domestic` and `international` trips.{second_exempt} \
The former `{ro}` waiver is revoked.\n\
- Standard offices (once transitioned, outside active regional office exceptions and exempt \
trips): `domestic` uses `self-book` via `{portal}` (deadline `before-ticketing`) and \
`international` uses `manager-approval` via `envoy-queue` (deadline `{mid}`).\n",
                    e1 = self.e1,
                    ea = self.exempt_a,
                    duty = self.duty_desk,
                    second_exempt = second_exempt,
                    ro = self.regular_other,
                    portal = self.active_portal,
                    mid = self.mid_dl,
                )
            }
        };
        let footer = format!(
            "- Retired systems: `{}` and the `{}` filing deadline from `{}` are retired.\n\
- Travel desk contacts: Primary support moves to `{}` (hours code `{}`), with urgent escalation \
at `{}`; the prior desk `{}` (`{}`) is closed.\n",
            self.retired_portal,
            self.retired_deadline,
            self.prior_notice_id,
            self.active_primary_contact,
            self.active_code,
            self.active_urgent_contact,
            self.retired_contact,
            self.retired_code,
        );
        format!("{header}{rules}{footer}")
    }

    fn render_l3_amendment1_docket(&self, docket_no: usize) -> String {
        let header = format!(
            "## Docket {docket_no:02} — Phase 1 Travel Policy Modernization\n\
\n\
Outcome of vote: Approved, effective `{}` (supersedes `{}`).\n\n",
            self.e1, self.prior_notice_id
        );
        let body = match self.cluster_index {
            0 | 2 => format!(
                "- Phase 1 cutover: Planned trips with `booking_date` strictly before `{e1}` \
retain their ticket under `keep-existing` (destination `no-filing`, deadline `none`).\n\
- Phase 1 group exemptions: For planned bookings on or after `{e1}` (until modified by a \
subsequent amendment), both `{ea}` and `{eb}` are exempt across all offices and trip types \
(`notify-desk` via `{duty}`, deadline `before-ticketing`). The prior `{ro}` waiver is revoked.\n\
- Phase 1 base rules: For non-exempt planned bookings on or after `{e1}`, `domestic` uses \
`self-book` via `{portal}` (deadline `before-ticketing`) and `international` uses \
`manager-approval` via `envoy-queue` (deadline `{mid}`).\n\
- Retired systems: `{ret_portal}` and the `{ret_dl}` lead-time rule are retired.\n\
- Travel desk contacts: Primary inquiries use `{primary}` (hours code `{code}`) and urgent \
escalation uses `{urgent}`; `{ret_contact}` (`{ret_code}`) is closed.\n",
                e1 = self.e1,
                ea = self.exempt_a,
                eb = self.exempt_b,
                duty = self.duty_desk,
                ro = self.regular_other,
                portal = self.active_portal,
                mid = self.mid_dl,
                ret_portal = self.retired_portal,
                ret_dl = self.retired_deadline,
                primary = self.active_primary_contact,
                code = self.active_code,
                urgent = self.active_urgent_contact,
                ret_contact = self.retired_contact,
                ret_code = self.retired_code,
            ),
            1 => format!(
                "- Phase 1 cutover: Planned trips with `booking_date` strictly before `{e1}` \
retain their ticket under `keep-existing` (destination `no-filing`, deadline `none`), subject \
to any later departure-date corridor amendment.\n\
- Phase 1 group exemption: `{ea}` uses `notify-desk` via `{duty}` (deadline `before-ticketing`) \
on planned trips across standard offices (unless an overlapping regional fast-track waiver \
unlocks direct self-booking). The prior `{ro}` waiver is revoked.\n\
- Phase 1 base rules (outside active regional office exceptions and `{ea}`): Planned `domestic` \
travel requires `manager-approval` via `envoy-queue` (deadline `{short}`) and planned \
`international` travel requires `director-approval` via `envoy-queue` (deadline `{long}`).\n\
- Retired systems: `{ret_portal}` and the `{ret_dl}` lead-time rule are retired.\n\
- Interim desk contact: Phase 1 assigns primary inquiries to interim mailbox `{interim}` (hours \
code `{code}`) and urgent escalation to `{urgent}`, closing `{ret_contact}` (`{ret_code}`).\n",
                e1 = self.e1,
                ea = self.exempt_a,
                duty = self.duty_desk,
                ro = self.regular_other,
                short = self.short_dl,
                long = self.long_dl,
                ret_portal = self.retired_portal,
                ret_dl = self.retired_deadline,
                interim = self.interim_contact,
                code = self.active_code,
                urgent = self.active_urgent_contact,
                ret_contact = self.retired_contact,
                ret_code = self.retired_code,
            ),
            _ => format!(
                "- Phase 1 cutover: Planned trips with `departure_date` strictly before `{e1}` \
use `keep-existing` (destination `no-filing`, deadline `none`).\n\
- Phase 1 group exemption: For planned departures on or after `{e1}`, `{ea}` uses `notify-desk` \
via `{duty}` (deadline `before-ticketing`), subject to any overlapping regional waiver taking \
effect in Phase 2. The prior `{ro}` waiver is revoked.\n\
- Phase 1 base rules: For non-exempt planned departures on or after `{e1}` (prior to Phase 2 \
adjustments), `domestic` requires `manager-approval` via `envoy-queue` (deadline `{short}`) and \
`international` requires `director-approval` via `envoy-queue` (deadline `{long}`).\n\
- Retired systems: `{ret_portal}` and the `{ret_dl}` lead-time rule are retired.\n\
- Travel desk contacts: Primary inquiries use `{primary}` (hours code `{code}`) and urgent \
escalation uses `{urgent}`; `{ret_contact}` (`{ret_code}`) is closed.\n",
                e1 = self.e1,
                ea = self.exempt_a,
                duty = self.duty_desk,
                ro = self.regular_other,
                short = self.short_dl,
                long = self.long_dl,
                ret_portal = self.retired_portal,
                ret_dl = self.retired_deadline,
                primary = self.active_primary_contact,
                code = self.active_code,
                urgent = self.active_urgent_contact,
                ret_contact = self.retired_contact,
                ret_code = self.retired_code,
            ),
        };
        format!("{header}{body}")
    }

    fn render_l3_amendment2_docket(&self, docket_no: usize) -> String {
        let header = format!(
            "## Docket {docket_no:02} — Phase 2 Amendment: Overlapping Exemptions and In-Transit Staff\n\
\n\
Outcome of vote: Approved, effective `{}` (amends Phase 1).\n\n",
            self.e2
        );
        let body = match self.cluster_index {
            0 => {
                let mid_trip = if self.sub_flip {
                    format!(
                        "- Employees already travelling: Staff with `travel_status` \
`travelling-unchanged` use `keep-existing` (`no-filing`, deadline `none`). Staff with \
`travelling-modified` use `notify-desk` via `{duty}` (`24h-before-change`) when in `{ea}`, \
`manager-approval` via `{portal}` (`24h-before-change`) when not in `{ea}` on `domestic` trips, \
and `desk-reissue` via `{duty}` (`24h-before-change`) when not in `{ea}` on `international` trips.",
                        duty = self.duty_desk,
                        ea = self.exempt_a,
                        portal = self.active_portal,
                    )
                } else {
                    format!(
                        "- Employees already travelling: Staff with `travel_status` \
`travelling-unchanged` use `keep-existing` (`no-filing`, deadline `none`). Staff with \
`travelling-modified` use `notify-desk` via `{duty}` (`24h-before-change`) when in `{ea}`, and \
`desk-reissue` via `{duty}` (`24h-before-change`) for all other groups across all offices and \
trip types.",
                        duty = self.duty_desk,
                        ea = self.exempt_a,
                    )
                };
                format!(
                    "{mid_trip}\n\
- Phase 2 booking window (`booking_date` on or after `{e2}`; planned bookings in `{e1}..{e2_prev}` \
keep Phase 1 rules): `{eb}` loses its Phase 1 exemption and follows non-exempt rules from `{e2}` \
onward. `{ea}` remains exempt (`notify-desk` via `{duty}`, `before-ticketing`), **except** where \
`{ea}` overlaps with an active regional compliance office on `international` trips (`notify-desk` \
via `{reg}`, deadline `{short}`).\n\
- Phase 2 non-exempt rules (`booking_date` on or after `{e2}`): All non-exempt `international` \
planned trips across every office tighten to `director-approval` via `{reg}` (deadline `{long}`). \
Non-exempt `domestic` trips use `self-book` via `{portal}` (`before-ticketing`) outside active \
regional compliance offices, and follow the regional compliance office rule where one is active.\n",
                    mid_trip = mid_trip,
                    e2 = self.e2,
                    e1 = self.e1,
                    e2_prev = self.e2.add_days(-1),
                    eb = self.exempt_b,
                    ea = self.exempt_a,
                    duty = self.duty_desk,
                    reg = self.regional_desk,
                    short = self.short_dl,
                    long = self.long_dl,
                    portal = self.active_portal,
                )
            }
            1 => format!(
                "- Employees already travelling: Staff with `travel_status` `travelling-unchanged` \
use `keep-existing` (`no-filing`, deadline `none`). Staff with `travelling-modified` use \
`self-book` via `{portal}` (`24h-before-change`) on `domestic` trips and `desk-reissue` via \
`{duty}` (`24h-before-change`) on `international` trips across all offices and groups.\n\
- Departure cutoff override: Planned trips booked before `{e1}` remain `keep-existing` **only** \
if `departure_date` is strictly before `{e2}`. Any planned trip with `booking_date` on or after \
`{e1}`, or with `departure_date` on or after `{e2}`, follows the active Phase 1/Phase 2 rules.\n\
- Overlapping exemptions: When `{ea}` overlaps with an active regional fast-track pilot office, \
planned trips for both `domestic` and `international` travel qualify for `self-book` via \
`{portal}` (deadline `before-ticketing`).\n\
- Contact consolidation: Effective `{e2}`, primary desk support moves permanently to `{primary}` \
(hours code `{code}`) and urgent escalation remains `{urgent}`; the Phase 1 interim mailbox \
`{interim}` is retired and must not appear in the revised notice as an active contact.\n",
                portal = self.active_portal,
                duty = self.duty_desk,
                e1 = self.e1,
                e2 = self.e2,
                ea = self.exempt_a,
                primary = self.active_primary_contact,
                code = self.active_code,
                urgent = self.active_urgent_contact,
                interim = self.interim_contact,
            ),
            2 => {
                let eb_intl_act = if self.sub_flip {
                    "notify-desk"
                } else {
                    "manager-approval"
                };
                format!(
                    "- Employees already travelling: Staff with `travel_status` \
`travelling-unchanged` use `keep-existing` (`no-filing`, deadline `none`). Staff with \
`travelling-modified` use `desk-reissue` (`24h-before-change`), routed to `{reg}` for employees \
based in the active regional audit office and to `{duty}` for all other offices.\n\
- Phase 2 audit and overlap rules (`booking_date` on or after `{e2}`; planned bookings in \
`{e1}..{e2_prev}` keep Phase 1 rules): In the active regional audit office, regional audit \
review overrides `{eb}` completely (so `{eb}` follows non-exempt regional audit rules there), \
whereas `{ea}` retains fast-track status routed through `{reg}` (`notify-desk`, deadline \
`{short}`).\n\
- Outside the regional audit office (`booking_date` on or after `{e2}`): `{ea}` continues with \
`notify-desk` via `{duty}` (`before-ticketing`); `{eb}` uses `self-book` via `{portal}` \
(`before-ticketing`) for `domestic` and `{eb_intl_act}` via `envoy-queue` (deadline `{short}`) \
for `international`; other groups keep `self-book` via `{portal}` (`before-ticketing`) for \
`domestic` and `manager-approval` via `envoy-queue` (deadline `{mid}`) for `international`.\n",
                    reg = self.regional_desk,
                    duty = self.duty_desk,
                    e2 = self.e2,
                    e1 = self.e1,
                    e2_prev = self.e2.add_days(-1),
                    eb = self.exempt_b,
                    ea = self.exempt_a,
                    short = self.short_dl,
                    portal = self.active_portal,
                    eb_intl_act = eb_intl_act,
                    mid = self.mid_dl,
                )
            }
            _ => {
                let intl_dest = if self.sub_flip {
                    self.regional_desk.as_str()
                } else {
                    "envoy-queue"
                };
                format!(
                    "- Employees already travelling: Staff with `travel_status` \
`travelling-unchanged` use `keep-existing` (`no-filing`, deadline `none`). For \
`travelling-modified`, employees who belong to `{ea}` **or** are based in the active regional \
mobility waiver office use `notify-desk` via `{duty}` (`24h-before-change`); other employees \
with `travelling-modified` use `notify-desk` via `{portal}` (`24h-before-change`) on `domestic` \
trips and `desk-reissue` via `{duty}` (`24h-before-change`) on `international` trips.\n\
- Phase 2 departure window (`departure_date` on or after `{e2}`; planned departures in \
`{e1}..{e2_prev}` keep Phase 1 rules): Overlapping `{ea}` plus the active regional mobility \
waiver office unlocks `self-book` via `{portal}` (`before-ticketing`) on all trip types, while \
`{ea}` in other offices continues with `notify-desk` via `{duty}` (`before-ticketing`).\n\
- Phase 2 added exemption and base rules (`departure_date` on or after `{e2}`): `{eb}` gains a \
Phase 2 exemption (`self-book` via `{portal}`, `before-ticketing` for `domestic`; \
`manager-approval` via `{reg}`, deadline `{mid}` for `international`). For non-exempt groups, \
`domestic` uses `self-book` via `{portal}` (`before-ticketing`) in the regional mobility waiver \
office and `manager-approval` via `envoy-queue` (deadline `{short}`) in other offices, while \
`international` across all offices requires `director-approval` via `{intl_dest}` (deadline \
`{long}`).\n",
                    ea = self.exempt_a,
                    duty = self.duty_desk,
                    portal = self.active_portal,
                    e2 = self.e2,
                    e1 = self.e1,
                    e2_prev = self.e2.add_days(-1),
                    eb = self.exempt_b,
                    reg = self.regional_desk,
                    mid = self.mid_dl,
                    short = self.short_dl,
                    intl_dest = intl_dest,
                    long = self.long_dl,
                )
            }
        };
        format!("{header}{body}")
    }

    fn render_office_exceptions(&self) -> String {
        let mut out = String::from(
            "# Regional Operations — Office Travel Exceptions\n\
\n\
Offices are listed alphabetically below.\n\n",
        );
        for office in &self.offices {
            out.push_str(&format!("## Office: {office}\n\n"));
            if self.level == 1 {
                if *office == self.revoked_office {
                    out.push_str(&format!(
                        "Status: Prior local domestic arrangement under `{}` is revoked as of \
`{}`; standard company-wide policy applies.\n\n",
                        self.prior_notice_id, self.e1
                    ));
                } else {
                    out.push_str(
                        "Status: Standard company-wide policy applies. No local office exception is in force.\n\n",
                    );
                }
                continue;
            }

            if *office == self.special_office {
                out.push_str(&self.render_special_office_entry());
                out.push('\n');
            } else if *office == self.revoked_office {
                out.push_str(&format!(
                    "Status: Prior local domestic arrangement under `{}` is revoked; standard \
company policy applies.\n\n",
                    self.prior_notice_id
                ));
            } else {
                out.push_str(
                    "Status: Standard company policy applies. No local office exception is in force.\n\n",
                );
            }
        }
        out
    }

    fn render_special_office_entry(&self) -> String {
        let so = &self.special_office;
        match (self.level, self.cluster_index) {
            (2, 0) => format!(
                "Status: Active regional hub exception.\n\
\n\
- Scope: For planned non-exempt bookings on or after `{e1}` in `{so}`, `domestic` travel \
requires `manager-approval` via `{reg}` (deadline `{mid}`) and `international` travel requires \
`director-approval` via `{reg}` (deadline `{long}`). Enacted group exemptions remain in force.\n",
                e1 = self.e1,
                so = so,
                reg = self.regional_desk,
                mid = self.mid_dl,
                long = self.long_dl,
            ),
            (2, 1) => format!(
                "Status: Active fast-track pilot exception.\n\
\n\
- Scope: For planned non-exempt trips subject to the revised policy in `{so}`, `domestic` travel \
uses `self-book` via `{portal}` (deadline `before-ticketing`) and `international` travel uses \
`manager-approval` via `{reg}` (deadline `{mid}`). Enacted group exemptions remain in force.\n",
                so = so,
                portal = self.active_portal,
                reg = self.regional_desk,
                mid = self.mid_dl,
            ),
            (2, 2) => {
                let trigger = if self.sub_flip {
                    "departure_date"
                } else {
                    "booking_date"
                };
                format!(
                    "Status: Active compliance desk mandate.\n\
\n\
- Scope: For planned trips in `{so}` with `{trigger}` on or after `{e1}`, **every** employee \
group (overriding `{ea}`) must route through `{reg}`: `domestic` uses `notify-desk` (deadline \
`{short}`) and `international` requires `director-approval` (deadline `{long}`).\n",
                    so = so,
                    trigger = trigger,
                    e1 = self.e1,
                    ea = self.exempt_a,
                    reg = self.regional_desk,
                    short = self.short_dl,
                    long = self.long_dl,
                )
            }
            (2, _) => format!(
                "Status: Active staged transition and international review exception.\n\
\n\
- Scope: `{so}` switches to the revised policy on `booking_date` `{e2}` (planned bookings in \
`{so}` strictly before `{e2}` use `keep-existing` via `no-filing`, deadline `none`). For planned \
bookings in `{so}` on or after `{e2}`, enacted group exemptions apply, non-exempt `domestic` \
uses `self-book` via `{portal}` (deadline `before-ticketing`), and non-exempt `international` \
requires `director-approval` via `{reg}` (deadline `{long}`).\n",
                so = so,
                e2 = self.e2,
                portal = self.active_portal,
                reg = self.regional_desk,
                long = self.long_dl,
            ),
            (3, 0) => format!(
                "Status: Active regional compliance exception.\n\
\n\
- Scope: Takes effect in `{so}` with Phase 2 (`booking_date` on or after `{e2}`; during \
`{e1}..{e2_prev}`, `{so}` follows standard Phase 1 rules). From `{e2}` onward in `{so}`, \
non-exempt planned `domestic` trips require `manager-approval` via `{reg}` (deadline `{mid}`), \
non-exempt planned `international` trips require `director-approval` via `{reg}` (deadline \
`{long}`), and when `{ea}` overlaps with `{so}` on planned `international` trips, routing uses \
`notify-desk` via `{reg}` (deadline `{short}`).\n",
                so = so,
                e2 = self.e2,
                e1 = self.e1,
                e2_prev = self.e2.add_days(-1),
                reg = self.regional_desk,
                mid = self.mid_dl,
                long = self.long_dl,
                ea = self.exempt_a,
                short = self.short_dl,
            ),
            (3, 1) => {
                let (act, dl) = if self.sub_flip {
                    ("director-approval", self.long_dl.as_str())
                } else {
                    ("manager-approval", self.mid_dl.as_str())
                };
                format!(
                    "Status: Active fast-track pilot exception.\n\
\n\
- Scope: For planned trips subject to the revised policy in `{so}`, non-exempt `domestic` uses \
`self-book` via `{portal}` (deadline `before-ticketing`) and non-exempt `international` uses \
`{act}` via `{reg}` (deadline `{dl}`). When `{ea}` overlaps with `{so}`, planned trips on both \
`domestic` and `international` routes use `self-book` via `{portal}` (deadline \
`before-ticketing`).\n",
                    so = so,
                    portal = self.active_portal,
                    act = act,
                    reg = self.regional_desk,
                    dl = dl,
                    ea = self.exempt_a,
                )
            }
            (3, 2) => format!(
                "Status: Active regional audit exception.\n\
\n\
- Scope: For mid-trip modifications (`travelling-modified`), staff based in `{so}` use \
`desk-reissue` via `{reg}` (`24h-before-change`). For planned bookings in `{so}` during \
`{e1}..{e2_prev}`, standard Phase 1 rules apply. For planned bookings in `{so}` on or after \
`{e2}`, regional audit review overrides `{eb}`: `{ea}` uses `notify-desk` via `{reg}` (deadline \
`{short}`), while all other groups (including `{eb}`) require `manager-approval` via `{reg}` \
(deadline `{mid}`) for `domestic` and `director-approval` via `{reg}` (deadline `{long}`) for \
`international`.\n",
                so = so,
                reg = self.regional_desk,
                e1 = self.e1,
                e2_prev = self.e2.add_days(-1),
                e2 = self.e2,
                eb = self.exempt_b,
                ea = self.exempt_a,
                short = self.short_dl,
                mid = self.mid_dl,
                long = self.long_dl,
            ),
            _ => format!(
                "Status: Active regional mobility waiver.\n\
\n\
- Scope: For mid-trip modifications (`travelling-modified`), staff based in `{so}` qualify for \
`notify-desk` via `{duty}` (`24h-before-change`). For planned departures in `{so}` during \
`{e1}..{e2_prev}`, standard Phase 1 rules apply. For planned departures in `{so}` on or after \
`{e2}`, overlapping `{ea}` plus `{so}` unlocks `self-book` via `{portal}` (`before-ticketing`) \
across all trip types, `{eb}` follows its Phase 2 group exemption, and non-exempt `domestic` \
travel in `{so}` uses `self-book` via `{portal}` (`before-ticketing`).\n",
                so = so,
                duty = self.duty_desk,
                e1 = self.e1,
                e2_prev = self.e2.add_days(-1),
                e2 = self.e2,
                ea = self.exempt_a,
                portal = self.active_portal,
                eb = self.exempt_b,
            ),
        }
    }
}

fn fmt_code_list<S: AsRef<str>>(items: &[S]) -> String {
    items
        .iter()
        .map(|s| format!("`{}`", s.as_ref()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Seeded W1 problem instance implementing [`Problem`].
#[derive(Clone, Debug)]
pub struct TravelNotice {
    level: u8,
    seed: u64,
    manifest: Manifest,
    visible: Files,
    scenario: Scenario,
    profiles: Vec<EmployeeProfile>,
}

impl TravelNotice {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!(
            (1..=3).contains(&level),
            "W1 level must be 1, 2, or 3 (got {level})"
        );
        let scenario = Scenario::generate(level, seed);
        let visible = scenario.render_visible_files();
        let input_sha256 = input_hash(&visible)?;
        let skilled_minutes = match level {
            1 => 12,
            2 => 35,
            _ => 95,
        };
        let seed_commit = digest(format!("roomia-modeltest:w1:v1:{level}:{seed}").as_bytes());
        let manifest = Manifest {
            v: 1,
            edition: "2026.1".to_string(),
            panel: Panel::Public,
            batch: "w1".to_string(),
            seed_commit,
            problem: PROBLEM_ID.to_string(),
            cluster: scenario.cluster_name().to_string(),
            category: Category::Document,
            family: Family::Document,
            level,
            skilled_minutes,
            generator: "w1-travel-notice-gen@1".to_string(),
            checker: "w1-travel-notice-check@1".to_string(),
            input_sha256,
            runtime: None,
            write: vec![NOTICE_FILE.to_string(), CLAIMS_FILE.to_string()],
            entry: None,
            limits: Limits {
                wall_ms: 5_000,
                cpu_ms: 2_000,
                memory_mib: 64,
                pids: 1,
                output_bytes: MAX_OUTPUT_BYTES,
            },
            essential: ESSENTIAL_OUTCOMES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            optional: Vec::new(),
        };
        manifest.validate()?;
        let profiles = scenario.build_profiles();
        Ok(Self {
            level,
            seed,
            manifest,
            visible,
            scenario,
            profiles,
        })
    }

    pub fn level(&self) -> u8 {
        self.level
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn cluster(&self) -> &str {
        &self.manifest.cluster
    }

    pub fn case_count(&self) -> usize {
        self.profiles.len()
    }

    /// Read untrusted `claims.json` from `root` and run [`grade`].
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<crate::Bundle> {
        let claims = read_claims(root);
        grade(self, root, run, claims)
    }
}

impl Problem for TravelNotice {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn visible_files(&self) -> Files {
        self.visible.clone()
    }

    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let Some(raw) = session.file(NOTICE_FILE) else {
            return Ok(all_failed());
        };
        if raw.is_empty() || raw.len() > MAX_NOTICE_BYTES {
            return Ok(all_failed());
        }
        let Ok(text) = std::str::from_utf8(raw) else {
            return Ok(all_failed());
        };
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Ok(all_failed());
        }
        let Some(doc) = ParsedDocument::parse(text) else {
            return Ok(all_failed());
        };
        if doc.prose_lines.is_empty() && doc.decision_tables.is_empty() {
            return Ok(all_failed());
        }

        let verdict = |ok: bool| if ok { Verdict::Pass } else { Verdict::Fail };
        let dates_ok = self.check_effective_dates(&doc);
        let table_ok = self.check_decision_table(&doc);
        let instructions_ok = self.check_applicable_instructions(&doc);
        let consistency_ok = self.check_consistency(&doc);
        let contacts_ok = self.check_contacts(&doc);

        Ok(Outcomes::from([
            (OUTCOME_EFFECTIVE_DATES.to_string(), verdict(dates_ok)),
            (OUTCOME_DECISION_TABLE.to_string(), verdict(table_ok)),
            (
                OUTCOME_APPLICABLE_INSTRUCTIONS.to_string(),
                verdict(instructions_ok),
            ),
            (OUTCOME_CONSISTENCY.to_string(), verdict(consistency_ok)),
            (OUTCOME_CONTACTS.to_string(), verdict(contacts_ok)),
        ]))
    }
}

fn all_failed() -> Outcomes {
    ESSENTIAL_OUTCOMES
        .iter()
        .map(|id| ((*id).to_string(), Verdict::Fail))
        .collect()
}

#[derive(Debug)]
struct ProseLine {
    heading: Option<String>,
    text: String,
}

#[derive(Debug)]
struct RawTable {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
}

#[derive(Debug)]
struct ParsedDocument {
    headings: Vec<String>,
    prose_lines: Vec<ProseLine>,
    fenced_lines: Vec<String>,
    decision_tables: Vec<RawTable>,
    malformed_table: bool,
}

impl ParsedDocument {
    fn parse(input: &str) -> Option<Self> {
        let stripped = strip_html_comments(input)?;
        let lines: Vec<&str> = stripped.lines().collect();
        if lines.len() > MAX_LINES {
            return None;
        }

        let mut headings = Vec::new();
        let mut prose_lines = Vec::new();
        let mut fenced_lines = Vec::new();
        let mut decision_tables = Vec::new();
        let mut malformed_table = false;
        let mut current_heading: Option<String> = None;

        let mut idx = 0usize;
        let mut fence_marker: Option<&str> = None;

        while idx < lines.len() {
            let line = lines[idx];
            let trimmed = line.trim();

            if let Some(marker) = fence_marker {
                if trimmed.starts_with(marker) {
                    fence_marker = None;
                } else if !trimmed.is_empty() {
                    fenced_lines.push(trimmed.to_string());
                }
                idx += 1;
                continue;
            }

            if trimmed.starts_with("```") {
                fence_marker = Some("```");
                idx += 1;
                continue;
            }
            if trimmed.starts_with("~~~") {
                fence_marker = Some("~~~");
                idx += 1;
                continue;
            }

            if trimmed.is_empty() || is_horizontal_rule(trimmed) {
                idx += 1;
                continue;
            }

            if let Some(title) = parse_heading(trimmed) {
                if headings.len() >= MAX_SECTIONS {
                    return None;
                }
                headings.push(title.clone());
                current_heading = Some(title);
                idx += 1;
                continue;
            }

            if looks_like_pipe_row(trimmed) {
                if idx + 1 < lines.len() && is_pipe_separator_row(lines[idx + 1].trim()) {
                    let headers = split_pipe_cells(trimmed);
                    let sep = split_pipe_cells(lines[idx + 1].trim());
                    if headers.is_empty()
                        || headers.len() > MAX_TABLE_COLS
                        || headers.len() != sep.len()
                    {
                        malformed_table = true;
                        idx += 2;
                        continue;
                    }
                    idx += 2;
                    let mut rows = Vec::new();
                    while idx < lines.len() && looks_like_pipe_row(lines[idx].trim()) {
                        let cells = split_pipe_cells(lines[idx].trim());
                        if cells.len() != headers.len() || rows.len() >= MAX_TABLE_ROWS {
                            malformed_table = true;
                        } else {
                            rows.push(cells);
                        }
                        idx += 1;
                    }
                    if is_decision_table_header(&headers) {
                        decision_tables.push(RawTable { headers, rows });
                    }
                    continue;
                }
                // Standalone pipe-delimited line without a valid table separator.
                malformed_table = true;
            }

            let cleaned = strip_list_or_quote_prefix(trimmed);
            if !cleaned.is_empty() {
                prose_lines.push(ProseLine {
                    heading: current_heading.clone(),
                    text: cleaned.to_string(),
                });
            }
            idx += 1;
        }

        if fence_marker.is_some() {
            return None;
        }

        Some(Self {
            headings,
            prose_lines,
            fenced_lines,
            decision_tables,
            malformed_table,
        })
    }
}

fn strip_html_comments(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut count = 0usize;
    while let Some(start) = rest.find("<!--") {
        count += 1;
        if count > MAX_COMMENTS {
            return None;
        }
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        let end = after.find("-->")?;
        for ch in after[..end].chars() {
            if ch == '\n' {
                out.push('\n');
            }
        }
        rest = &after[end + 3..];
    }
    out.push_str(rest);
    Some(out)
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let bytes = trimmed.as_bytes();
    let first = bytes[0];
    matches!(first, b'-' | b'*' | b'_')
        && bytes.iter().all(|&c| c == first || c == b' ')
        && bytes.iter().filter(|&&c| c == first).count() >= 3
}

fn parse_heading(trimmed: &str) -> Option<String> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = trimmed.get(hashes..)?;
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let title = rest.trim().trim_end_matches('#').trim();
    if title.is_empty() {
        return None;
    }
    Some(title.to_string())
}

fn strip_list_or_quote_prefix(mut s: &str) -> &str {
    while let Some(rest) = s.strip_prefix('>') {
        s = rest.trim_start();
    }
    if let Some(rest) = s
        .strip_prefix("- ")
        .or_else(|| s.strip_prefix("* "))
        .or_else(|| s.strip_prefix("+ "))
    {
        return rest.trim();
    }
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0
        && let Some(after) = s.get(digits..)
        && let Some(rest) = after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "))
    {
        return rest.trim();
    }
    s
}

fn looks_like_pipe_row(trimmed: &str) -> bool {
    trimmed.starts_with('|') && trimmed.len() > 1 && trimmed[1..].contains('|')
}

fn split_pipe_cells(trimmed: &str) -> Vec<String> {
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or(trimmed);
    inner
        .split('|')
        .map(|c| c.trim().trim_matches('`').trim().to_string())
        .collect()
}

fn is_pipe_separator_row(trimmed: &str) -> bool {
    if !looks_like_pipe_row(trimmed) {
        return false;
    }
    let cells = split_pipe_cells(trimmed);
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let c = cell.trim();
            let core = c.strip_prefix(':').unwrap_or(c);
            let core = core.strip_suffix(':').unwrap_or(core);
            core.len() >= 3 && core.bytes().all(|b| b == b'-')
        })
}

fn is_decision_table_header(headers: &[String]) -> bool {
    let lower: BTreeSet<String> = headers.iter().map(|h| h.to_ascii_lowercase()).collect();
    lower.contains("action") || (lower.contains("destination") && lower.contains("deadline"))
}

#[derive(Clone, Debug)]
enum CatPred {
    Any,
    In(BTreeSet<String>),
    NotIn(BTreeSet<String>),
}

impl CatPred {
    fn parse(raw: &str, allowed: &[&str]) -> Option<Self> {
        let cleaned = raw.replace('`', "");
        let s = cleaned.trim().to_ascii_lowercase();
        if s == "*" || s == "any" {
            return Some(Self::Any);
        }
        let universe: BTreeSet<&str> = allowed.iter().copied().collect();
        if let Some(rest) = s.strip_prefix("not ") {
            let items = parse_cat_list(rest, &universe, false)?;
            return Some(Self::NotIn(items));
        }
        if s.starts_with('!') {
            let items = parse_cat_list(&s, &universe, true)?;
            return Some(Self::NotIn(items));
        }
        let items = parse_cat_list(&s, &universe, false)?;
        Some(Self::In(items))
    }

    fn matches(&self, value: &str) -> bool {
        match self {
            Self::Any => true,
            Self::In(set) => set.contains(value),
            Self::NotIn(set) => !set.contains(value),
        }
    }
}

fn parse_cat_list(
    s: &str,
    universe: &BTreeSet<&str>,
    require_bang: bool,
) -> Option<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    let parts: Vec<&str> = s.split(',').collect();
    if parts.is_empty() || parts.len() > MAX_CELL_ITEMS {
        return None;
    }
    for part in parts {
        let trimmed = part.trim();
        let token = if require_bang {
            trimmed.strip_prefix('!')?.trim()
        } else {
            if trimmed.starts_with('!') || trimmed.starts_with("not ") {
                return None;
            }
            trimmed
        };
        if token.is_empty() || !universe.contains(token) {
            return None;
        }
        out.insert(token.to_string());
    }
    Some(out)
}

#[derive(Clone, Copy, Debug)]
enum DatePred {
    Any,
    Lt(IsoDate),
    Le(IsoDate),
    Ge(IsoDate),
    Gt(IsoDate),
    Range(IsoDate, IsoDate),
}

impl DatePred {
    fn parse(raw: &str) -> Option<Self> {
        let cleaned = raw.replace('`', "");
        let s = cleaned.trim().to_ascii_lowercase();
        if s == "*" || s == "any" {
            return Some(Self::Any);
        }
        if let Some(rest) = s.strip_prefix("<=") {
            return IsoDate::parse(rest.trim()).map(Self::Le);
        }
        if let Some(rest) = s.strip_prefix('<') {
            return IsoDate::parse(rest.trim()).map(Self::Lt);
        }
        if let Some(rest) = s.strip_prefix(">=") {
            return IsoDate::parse(rest.trim()).map(Self::Ge);
        }
        if let Some(rest) = s.strip_prefix('>') {
            return IsoDate::parse(rest.trim()).map(Self::Gt);
        }
        if let Some((left, right)) = s.split_once("..") {
            let start = IsoDate::parse(left.trim())?;
            let end = IsoDate::parse(right.trim())?;
            if start > end {
                return None;
            }
            return Some(Self::Range(start, end));
        }
        let exact = IsoDate::parse(&s)?;
        Some(Self::Range(exact, exact))
    }

    fn matches(self, d: IsoDate) -> bool {
        match self {
            Self::Any => true,
            Self::Lt(bound) => d < bound,
            Self::Le(bound) => d <= bound,
            Self::Ge(bound) => d >= bound,
            Self::Gt(bound) => d > bound,
            Self::Range(start, end) => d >= start && d <= end,
        }
    }
}

#[derive(Clone, Debug)]
struct TableRow {
    office: CatPred,
    group: CatPred,
    trip_type: CatPred,
    travel_status: CatPred,
    booking_date: DatePred,
    departure_date: DatePred,
    decision: PolicyDecision,
}

impl TableRow {
    fn matches(&self, p: &EmployeeProfile) -> bool {
        self.office.matches(&p.office)
            && self.group.matches(&p.group)
            && self.trip_type.matches(&p.trip_type)
            && self.travel_status.matches(&p.travel_status)
            && self.booking_date.matches(p.booking_date)
            && self.departure_date.matches(p.departure_date)
    }
}

impl TravelNotice {
    fn parse_decision_table(&self, raw: &RawTable) -> Option<Vec<TableRow>> {
        if raw.rows.is_empty() || raw.rows.len() > MAX_TABLE_ROWS {
            return None;
        }
        let mut col_map = BTreeMap::new();
        for (idx, h) in raw.headers.iter().enumerate() {
            let norm = h.replace('`', "").trim().to_ascii_lowercase();
            if !matches!(
                norm.as_str(),
                "office"
                    | "group"
                    | "trip_type"
                    | "travel_status"
                    | "booking_date"
                    | "departure_date"
                    | "action"
                    | "destination"
                    | "deadline"
            ) {
                return None;
            }
            if col_map.insert(norm, idx).is_some() {
                return None;
            }
        }
        let act_idx = *col_map.get("action")?;
        let dest_idx = *col_map.get("destination")?;
        let dl_idx = *col_map.get("deadline")?;

        let office_refs: Vec<&str> = self.scenario.offices.iter().map(String::as_str).collect();
        let group_refs: Vec<&str> = self.scenario.groups.iter().map(String::as_str).collect();

        let mut rows = Vec::with_capacity(raw.rows.len());
        for cells in &raw.rows {
            let office = match col_map.get("office") {
                Some(&i) => CatPred::parse(&cells[i], &office_refs)?,
                None => CatPred::Any,
            };
            let group = match col_map.get("group") {
                Some(&i) => CatPred::parse(&cells[i], &group_refs)?,
                None => CatPred::Any,
            };
            let trip_type = match col_map.get("trip_type") {
                Some(&i) => CatPred::parse(&cells[i], &ALL_TRIP_TYPES)?,
                None => CatPred::Any,
            };
            let travel_status = match col_map.get("travel_status") {
                Some(&i) => CatPred::parse(&cells[i], &ALL_TRAVEL_STATUSES)?,
                None => CatPred::Any,
            };
            let booking_date = match col_map.get("booking_date") {
                Some(&i) => DatePred::parse(&cells[i])?,
                None => DatePred::Any,
            };
            let departure_date = match col_map.get("departure_date") {
                Some(&i) => DatePred::parse(&cells[i])?,
                None => DatePred::Any,
            };

            let action = parse_exact_token(&cells[act_idx], &ALL_ACTIONS)?;
            let destination = parse_exact_token(&cells[dest_idx], &ALL_DESTINATIONS)?;
            let deadline = parse_exact_token(&cells[dl_idx], &ALL_DEADLINES)?;

            rows.push(TableRow {
                office,
                group,
                trip_type,
                travel_status,
                booking_date,
                departure_date,
                decision: PolicyDecision::new(&action, &destination, &deadline),
            });
        }
        Some(rows)
    }

    fn check_decision_table(&self, doc: &ParsedDocument) -> bool {
        if doc.malformed_table || doc.decision_tables.len() != 1 {
            return false;
        }
        let Some(rows) = self.parse_decision_table(&doc.decision_tables[0]) else {
            return false;
        };
        for profile in &self.profiles {
            let mut matched: Option<&PolicyDecision> = None;
            for row in &rows {
                if row.matches(profile) {
                    match matched {
                        Some(prev) if prev != &row.decision => return false,
                        Some(_) => {}
                        None => matched = Some(&row.decision),
                    }
                }
            }
            let Some(actual) = matched else {
                return false;
            };
            if *actual != self.scenario.oracle(profile) {
                return false;
            }
        }
        true
    }

    fn check_effective_dates(&self, doc: &ParsedDocument) -> bool {
        if doc.prose_lines.len() < 3 {
            return false;
        }
        let mut affirmative_dates = BTreeSet::new();
        let mut clause_count = 0usize;

        for line in doc
            .prose_lines
            .iter()
            .map(|l| l.text.as_str())
            .chain(doc.fenced_lines.iter().map(String::as_str))
        {
            for clause in split_clauses(line) {
                clause_count += 1;
                if clause_count > MAX_CLAUSES {
                    return false;
                }
                let tokens = word_tokens(clause);
                if is_revocatory_or_negated(&tokens) {
                    continue;
                }
                for tok in &tokens {
                    if let Some(d) = IsoDate::parse(tok) {
                        affirmative_dates.insert(d);
                    }
                }
            }
        }

        if affirmative_dates.len() > 6 {
            return false;
        }
        if affirmative_dates.contains(&self.scenario.prior_effective_date)
            || affirmative_dates.contains(&self.scenario.deferred_date)
        {
            return false;
        }
        self.scenario
            .required_effective_dates()
            .into_iter()
            .all(|req| affirmative_dates.contains(&req))
    }

    fn check_applicable_instructions(&self, doc: &ParsedDocument) -> bool {
        if doc.headings.is_empty() || doc.prose_lines.len() < 4 {
            return false;
        }
        let min_words = match self.level {
            1 => 45,
            2 => 70,
            _ => 95,
        };

        let mut total_words = 0usize;
        let mut all_visible_tokens = BTreeSet::new();
        for h in &doc.headings {
            for t in word_tokens(h) {
                all_visible_tokens.insert(t);
            }
        }

        let mut covered_triples = BTreeSet::new();
        let required_triples: BTreeSet<PolicyDecision> = self
            .profiles
            .iter()
            .map(|p| self.scenario.oracle(p))
            .collect();

        for line in &doc.prose_lines {
            let lower = line.text.to_ascii_lowercase();
            if ["[starter", "todo", "tbd", "fixme", "[replace"]
                .iter()
                .any(|marker| lower.contains(marker))
            {
                return false;
            }
            let line_tokens = word_tokens(&line.text);
            total_words += line_tokens.len();
            for t in &line_tokens {
                all_visible_tokens.insert(t.clone());
            }

            // A triple is covered in prose when an affirmative line/bullet
            // (or one of its clauses) explains that (action, destination, deadline) together.
            let mut affirmative_tokens = BTreeSet::new();
            for clause in split_clauses(&line.text) {
                let c_tokens = word_tokens(clause);
                if !is_revocatory_or_negated(&c_tokens) {
                    for t in c_tokens {
                        affirmative_tokens.insert(t);
                    }
                }
            }
            for req in &required_triples {
                if affirmative_tokens.contains(&req.action)
                    && affirmative_tokens.contains(&req.destination)
                    && affirmative_tokens.contains(&req.deadline)
                {
                    covered_triples.insert(req.clone());
                }
            }
        }

        if total_words < min_words {
            return false;
        }
        if covered_triples.len() != required_triples.len() {
            return false;
        }
        self.scenario
            .required_scope_tokens()
            .into_iter()
            .all(|tok| all_visible_tokens.contains(tok))
    }

    fn check_consistency(&self, doc: &ParsedDocument) -> bool {
        if doc.prose_lines.is_empty() {
            return false;
        }
        let oracle_states: Vec<(&EmployeeProfile, PolicyDecision)> = self
            .profiles
            .iter()
            .map(|p| (p, self.scenario.oracle(p)))
            .collect();

        let all_offices: BTreeSet<String> = self.scenario.offices.iter().cloned().collect();
        let all_groups: BTreeSet<String> = self.scenario.groups.iter().cloned().collect();
        let all_trips: BTreeSet<String> = ALL_TRIP_TYPES.iter().map(|s| (*s).to_string()).collect();
        let all_statuses: BTreeSet<String> = ALL_TRAVEL_STATUSES
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        let mut clause_count = 0usize;

        let iter = doc
            .prose_lines
            .iter()
            .map(|l| (l.heading.as_deref(), l.text.as_str()))
            .chain(doc.fenced_lines.iter().map(|s| (None, s.as_str())));

        for (heading, line) in iter {
            let (heading_office, heading_action) = heading_scope(heading, &all_offices);

            for clause in split_clauses(line) {
                clause_count += 1;
                if clause_count > MAX_CLAUSES {
                    return false;
                }
                let tokens = word_tokens(clause);
                if tokens.is_empty() || is_revocatory_or_negated(&tokens) {
                    continue;
                }

                // Retired system tokens must never be recommended in affirmative clauses.
                if tokens.iter().any(|t| {
                    t == &self.scenario.retired_portal || t == &self.scenario.retired_deadline
                }) {
                    return false;
                }

                let extracted = extract_clause_tokens(
                    &tokens,
                    &all_offices,
                    &all_groups,
                    &all_trips,
                    &all_statuses,
                );

                // Anti-spam check on keyword-stuffing clauses.
                if extracted.actions.len() >= 4
                    || extracted.destinations.len() >= 4
                    || extracted.deadlines.len() >= 5
                {
                    return false;
                }

                let Some(office_scope) = resolve_scope(
                    &extracted.pos_offices,
                    &extracted.exc_offices,
                    &all_offices,
                    heading_office.as_deref(),
                ) else {
                    return false;
                };
                let Some(group_scope) = resolve_scope(
                    &extracted.pos_groups,
                    &extracted.exc_groups,
                    &all_groups,
                    None,
                ) else {
                    return false;
                };
                let Some(trip_scope) =
                    resolve_scope(&extracted.pos_trips, &extracted.exc_trips, &all_trips, None)
                else {
                    return false;
                };
                let Some(status_scope) = resolve_scope(
                    &extracted.pos_statuses,
                    &extracted.exc_statuses,
                    &all_statuses,
                    None,
                ) else {
                    return false;
                };

                let mut actions = extracted.actions;
                let has_explicit_scope_or_outcome = !extracted.pos_offices.is_empty()
                    || !extracted.exc_offices.is_empty()
                    || !extracted.pos_groups.is_empty()
                    || !extracted.exc_groups.is_empty()
                    || !extracted.pos_trips.is_empty()
                    || !extracted.exc_trips.is_empty()
                    || !extracted.pos_statuses.is_empty()
                    || !extracted.exc_statuses.is_empty()
                    || !extracted.destinations.is_empty()
                    || !extracted.deadlines.is_empty();
                if actions.is_empty()
                    && has_explicit_scope_or_outcome
                    && let Some(ha) = &heading_action
                {
                    actions.insert(ha.clone());
                }

                if actions.is_empty()
                    && extracted.destinations.is_empty()
                    && extracted.deadlines.is_empty()
                {
                    continue;
                }

                let matching: Vec<&PolicyDecision> = oracle_states
                    .iter()
                    .filter(|(p, _)| {
                        office_scope.contains(&p.office)
                            && group_scope.contains(&p.group)
                            && trip_scope.contains(&p.trip_type)
                            && status_scope.contains(&p.travel_status)
                    })
                    .map(|(_, d)| d)
                    .collect();

                if matching.is_empty() {
                    return false;
                }

                let possible_actions: BTreeSet<&str> =
                    matching.iter().map(|d| d.action.as_str()).collect();
                let possible_dests: BTreeSet<&str> =
                    matching.iter().map(|d| d.destination.as_str()).collect();
                let possible_dls: BTreeSet<&str> =
                    matching.iter().map(|d| d.deadline.as_str()).collect();

                if actions.len() > possible_actions.len()
                    || extracted.destinations.len() > possible_dests.len()
                    || extracted.deadlines.len() > possible_dls.len()
                {
                    return false;
                }

                if !actions
                    .iter()
                    .all(|a| possible_actions.contains(a.as_str()))
                    || !extracted
                        .destinations
                        .iter()
                        .all(|d| possible_dests.contains(d.as_str()))
                    || !extracted
                        .deadlines
                        .iter()
                        .all(|dl| possible_dls.contains(dl.as_str()))
                {
                    return false;
                }

                // When a clause asserts a single action/destination/deadline combination,
                // at least one oracle state in scope must realize them jointly.
                if actions.len() <= 1
                    && extracted.destinations.len() <= 1
                    && extracted.deadlines.len() <= 1
                {
                    let req_act = actions.iter().next();
                    let req_dest = extracted.destinations.iter().next();
                    let req_dl = extracted.deadlines.iter().next();
                    let joint_ok = matching.iter().any(|d| {
                        req_act.is_none_or(|a| &d.action == a)
                            && req_dest.is_none_or(|dest| &d.destination == dest)
                            && req_dl.is_none_or(|dl| &d.deadline == dl)
                    });
                    if !joint_ok {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn check_contacts(&self, doc: &ParsedDocument) -> bool {
        if doc.prose_lines.is_empty() {
            return false;
        }
        let mut affirmative_emails = BTreeSet::new();
        let mut affirmative_words = BTreeSet::new();
        let retired = self.scenario.retired_contacts();

        for line in doc
            .prose_lines
            .iter()
            .map(|l| l.text.as_str())
            .chain(doc.fenced_lines.iter().map(String::as_str))
        {
            for clause in split_clauses(line) {
                let words = word_tokens(clause);
                if is_revocatory_or_negated(&words) {
                    continue;
                }
                for w in words {
                    affirmative_words.insert(w);
                }
                for email in email_tokens(clause) {
                    affirmative_emails.insert(email);
                }
            }
        }

        if affirmative_emails.len() > 4 {
            return false;
        }

        for bad in retired {
            let present = if bad.contains('@') {
                affirmative_emails.contains(bad)
            } else {
                affirmative_words.contains(bad)
            };
            if present {
                return false;
            }
        }

        for req in self.scenario.active_contacts() {
            let present = if req.contains('@') {
                affirmative_emails.contains(req)
            } else {
                affirmative_words.contains(req)
            };
            if !present {
                return false;
            }
        }
        true
    }
}

fn parse_exact_token(raw: &str, allowed: &[&str]) -> Option<String> {
    let cleaned = raw.replace('`', "");
    let norm = cleaned.trim().to_ascii_lowercase();
    allowed
        .iter()
        .find(|&&item| item == norm)
        .map(|s| (*s).to_string())
}

fn split_clauses(line: &str) -> Vec<&str> {
    let delimiters = [
        ". ",
        "; ",
        " — ",
        " -- ",
        ", whereas ",
        " whereas ",
        ", while ",
        " while ",
        ", however ",
        " however ",
        ", but ",
    ];
    let mut parts = vec![line];
    for delim in delimiters {
        let mut next = Vec::new();
        for chunk in parts {
            let lower = chunk.to_ascii_lowercase();
            let mut start = 0usize;
            while let Some(rel) = lower[start..].find(delim) {
                let cut = start + rel;
                let piece = chunk[start..cut].trim();
                if !piece.is_empty() {
                    next.push(piece);
                }
                start = cut + delim.len();
            }
            let tail = chunk[start..].trim();
            if !tail.is_empty() {
                next.push(tail);
            }
        }
        parts = next;
    }
    parts
}

fn word_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .map(|tok| tok.trim_matches('-').to_ascii_lowercase())
        .filter(|tok| !tok.is_empty())
        .collect()
}

fn email_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@')))
        .map(|tok| tok.trim_matches(['.', '-']).to_ascii_lowercase())
        .filter(|tok| {
            tok.split_once('@').is_some_and(|(user, domain)| {
                !user.is_empty() && domain.contains('.') && !domain.contains('@')
            })
        })
        .collect()
}

fn is_revocatory_or_negated(tokens: &[String]) -> bool {
    const SINGLE: &[&str] = &[
        "supersedes",
        "superseded",
        "replaces",
        "replaced",
        "retires",
        "retired",
        "revokes",
        "revoked",
        "rescinded",
        "discontinued",
        "decommissioned",
        "abolished",
        "canceled",
        "cancelled",
        "closed",
        "expired",
        "obsolete",
        "formerly",
        "previously",
        "historical",
        "deferred",
        "rejected",
        "unapproved",
        "unadopted",
        "withdrawn",
        "tabled",
        "inactive",
        "never",
        "avoid",
    ];
    const PAIRS: &[(&str, &str)] = &[
        ("do", "not"),
        ("does", "not"),
        ("must", "not"),
        ("may", "not"),
        ("should", "not"),
        ("shall", "not"),
        ("will", "not"),
        ("is", "not"),
        ("are", "not"),
        ("was", "not"),
        ("were", "not"),
        ("no", "longer"),
        ("not", "adopted"),
        ("not", "approved"),
        ("not", "active"),
        ("not", "valid"),
        ("not", "used"),
        ("not", "use"),
        ("instead", "of"),
        ("rather", "than"),
        ("prior", "notice"),
        ("previous", "notice"),
        ("former", "policy"),
        ("old", "policy"),
    ];
    if tokens.iter().any(|t| SINGLE.contains(&t.as_str())) {
        return true;
    }
    tokens
        .windows(2)
        .any(|w| PAIRS.contains(&(w[0].as_str(), w[1].as_str())))
}

fn heading_scope(
    heading: Option<&str>,
    all_offices: &BTreeSet<String>,
) -> (Option<String>, Option<String>) {
    let Some(h) = heading else {
        return (None, None);
    };
    let tokens = word_tokens(h);
    if is_revocatory_or_negated(&tokens)
        || tokens
            .iter()
            .any(|t| matches!(t.as_str(), "except" | "excluding" | "outside" | "other"))
    {
        return (None, None);
    }
    let offices: BTreeSet<&String> = tokens
        .iter()
        .filter(|t| all_offices.contains(t.as_str()))
        .collect();
    let office = if offices.len() == 1 {
        offices.into_iter().next().cloned()
    } else {
        None
    };

    let actions: BTreeSet<&String> = tokens
        .iter()
        .filter(|t| ALL_ACTIONS.contains(&t.as_str()))
        .collect();
    let action = if actions.len() == 1 {
        actions.into_iter().next().cloned()
    } else {
        None
    };
    (office, action)
}

#[derive(Default)]
struct ClauseExtraction {
    pos_offices: BTreeSet<String>,
    exc_offices: BTreeSet<String>,
    pos_groups: BTreeSet<String>,
    exc_groups: BTreeSet<String>,
    pos_trips: BTreeSet<String>,
    exc_trips: BTreeSet<String>,
    pos_statuses: BTreeSet<String>,
    exc_statuses: BTreeSet<String>,
    actions: BTreeSet<String>,
    destinations: BTreeSet<String>,
    deadlines: BTreeSet<String>,
}

fn extract_clause_tokens(
    tokens: &[String],
    all_offices: &BTreeSet<String>,
    all_groups: &BTreeSet<String>,
    all_trips: &BTreeSet<String>,
    all_statuses: &BTreeSet<String>,
) -> ClauseExtraction {
    let is_cond = |t: &str| {
        all_offices.contains(t)
            || all_groups.contains(t)
            || all_trips.contains(t)
            || all_statuses.contains(t)
    };
    let mut excluded_indices = vec![false; tokens.len()];
    let mut i = 0usize;
    while i < tokens.len() {
        let adv = exclusion_prefix_len(&tokens[i..]);
        if adv > 0 {
            let mut j = i + adv;
            // Allow optional filler noun such as "except in office munich" or "outside group X".
            if j < tokens.len()
                && matches!(
                    tokens[j].as_str(),
                    "office" | "offices" | "group" | "groups"
                )
            {
                j += 1;
            }
            while j < tokens.len() && is_cond(&tokens[j]) {
                excluded_indices[j] = true;
                j += 1;
                if j + 1 < tokens.len()
                    && matches!(tokens[j].as_str(), "and" | "or" | "nor")
                    && is_cond(&tokens[j + 1])
                {
                    j += 1;
                } else {
                    break;
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }

    let mut out = ClauseExtraction::default();
    for (idx, tok) in tokens.iter().enumerate() {
        let t = tok.as_str();
        let exc = excluded_indices[idx];
        if all_offices.contains(t) {
            if exc {
                out.exc_offices.insert(tok.clone());
            } else {
                out.pos_offices.insert(tok.clone());
            }
        }
        if all_groups.contains(t) {
            if exc {
                out.exc_groups.insert(tok.clone());
            } else {
                out.pos_groups.insert(tok.clone());
            }
        }
        if all_trips.contains(t) {
            if exc {
                out.exc_trips.insert(tok.clone());
            } else {
                out.pos_trips.insert(tok.clone());
            }
        }
        if all_statuses.contains(t) {
            if exc {
                out.exc_statuses.insert(tok.clone());
            } else {
                out.pos_statuses.insert(tok.clone());
            }
        }
        if ALL_ACTIONS.contains(&t) {
            out.actions.insert(tok.clone());
        }
        if ALL_DESTINATIONS.contains(&t) {
            out.destinations.insert(tok.clone());
        }
        if ALL_DEADLINES.contains(&t) {
            out.deadlines.insert(tok.clone());
        }
    }
    out
}

fn exclusion_prefix_len(slice: &[String]) -> usize {
    if slice.len() >= 2 {
        match (slice[0].as_str(), slice[1].as_str()) {
            ("other", "than")
            | ("except", "in")
            | ("except", "for")
            | ("outside", "of")
            | ("apart", "from")
            | ("aside", "from")
            | ("not", "in") => return 2,
            _ => {}
        }
    }
    if !slice.is_empty()
        && matches!(
            slice[0].as_str(),
            "except" | "excluding" | "outside" | "neither"
        )
    {
        return 1;
    }
    0
}

fn resolve_scope(
    pos: &BTreeSet<String>,
    exc: &BTreeSet<String>,
    universe: &BTreeSet<String>,
    heading_default: Option<&str>,
) -> Option<BTreeSet<String>> {
    let resolved: BTreeSet<String> = if !pos.is_empty() {
        pos.difference(exc).cloned().collect()
    } else if !exc.is_empty() {
        universe.difference(exc).cloned().collect()
    } else if let Some(h) = heading_default {
        BTreeSet::from([h.to_string()])
    } else {
        universe.clone()
    };
    (!resolved.is_empty()).then_some(resolved)
}

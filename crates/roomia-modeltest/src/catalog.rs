//! The problems of each edition of the test.

use anyhow::Result;

use crate::{Family, Problem};

/// The edition this build tests.
pub const EDITION: &str = "2026.1";

/// One problem of an edition, built only when it is needed.
pub struct Entry {
    /// Unique in its edition: it is the `problem` of the observations, and what tells a finished
    /// session from one still to run.
    pub id: String,
    pub family: Family,
    pub level: u8,
    pub seed: u64,
    /// The scenario the problem came from.
    pub cluster: String,
    /// Builds the problem of this level and seed. Its manifest has the edition, family, level
    /// and cluster of the entry.
    pub make: fn(level: u8, seed: u64) -> Result<Box<dyn Problem>>,
}

impl Entry {
    pub fn build(&self) -> Result<Box<dyn Problem>> {
        (self.make)(self.level, self.seed)
    }
}

/// The problems of `edition`. Read the scenario from the generator so that
/// the catalog and the grader always agree on which observations belong together.
pub fn problems(edition: &str) -> Vec<Entry> {
    if edition != EDITION {
        return Vec::new();
    }
    type Maker = fn(u8, u64) -> Result<Box<dyn Problem>>;
    let makers: [Maker; 13] = [
        |level, seed| {
            Ok(Box::new(crate::travel_notice::TravelNotice::new(
                level, seed,
            )?))
        },
        |level, seed| Ok(Box::new(crate::booking::Booking::new(level, seed)?)),
        |level, seed| {
            Ok(Box::new(crate::card_settlement::CardSettlement::new(
                level, seed,
            )?))
        },
        |level, seed| {
            Ok(Box::new(crate::quotation_workbook::QuotationWorkbook::new(
                level, seed,
            )?))
        },
        |level, seed| {
            Ok(Box::new(crate::shipment_import::ShipmentImport::new(
                level, seed,
            )?))
        },
        |level, seed| {
            Ok(Box::new(crate::office_archive::OfficeArchive::new(
                level, seed,
            )?))
        },
        |level, seed| {
            Ok(Box::new(crate::payable_mailbox::PayableMailbox::new(
                level, seed,
            )?))
        },
        |level, seed| {
            Ok(Box::new(crate::dispatch_incident::DispatchIncident::new(
                level, seed,
            )?))
        },
        |level, seed| {
            Ok(Box::new(crate::event_announcement::EventAnnouncement::new(
                level, seed,
            )?))
        },
        |level, seed| {
            Ok(Box::new(crate::loyalty_audit::LoyaltyAudit::new(
                level, seed,
            )?))
        },
        |level, seed| {
            Ok(Box::new(crate::label_printer::LabelPrinter::new(
                level, seed,
            )?))
        },
        |level, seed| {
            Ok(Box::new(crate::festival_roster::FestivalRoster::new(
                level, seed,
            )?))
        },
        |level, seed| {
            Ok(Box::new(crate::equipment_move::EquipmentMove::new(
                level, seed,
            )?))
        },
    ];
    let mut entries = Vec::new();
    for make in makers {
        for level in 1..=3 {
            for seed in 1..=4 {
                let problem = make(level, seed).expect("invalid fixed edition fixture");
                let m = problem.manifest();
                entries.push(Entry {
                    id: format!("{}-{level}-{seed}", m.problem),
                    family: m.family,
                    level,
                    seed,
                    cluster: m.cluster.clone(),
                    make,
                });
            }
        }
    }
    entries
}

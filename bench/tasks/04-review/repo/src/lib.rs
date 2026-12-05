//! A stockroom: items on hand and short-lived holds placed by shopping carts.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub sku: String,
    pub name: String,
    pub unit_cents: u32,
    pub on_hand: u32,
}

/// Units set aside for a cart. A hold is active before `expires_at` and
/// expired from `expires_at` on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub id: u64,
    pub sku: String,
    pub qty: u32,
    pub expires_at: u64,
}

impl Hold {
    fn is_expired(&self, now: u64) -> bool {
        now > self.expires_at
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    UnknownSku(String),
    UnknownHold(u64),
    NotEnough { sku: String, wanted: u32, available: u32 },
    Expired(u64),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnknownSku(sku) => write!(f, "unknown sku {sku}"),
            Error::UnknownHold(id) => write!(f, "unknown hold {id}"),
            Error::NotEnough { sku, wanted, available } => {
                write!(f, "{sku}: wanted {wanted}, {available} available")
            }
            Error::Expired(id) => write!(f, "hold {id} expired"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Default)]
pub struct Stockroom {
    items: BTreeMap<String, Item>,
    holds: HashMap<u64, Hold>,
    /// Units held per SKU, kept in step with `holds` so `available` does not
    /// scan every hold.
    held: HashMap<String, u32>,
}

impl Stockroom {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an item, or adds to the stock of an existing one.
    pub fn receive(&mut self, sku: &str, name: &str, unit_cents: u32, qty: u32) {
        let item = self.items.entry(sku.to_string()).or_insert_with(|| Item {
            sku: sku.to_string(),
            name: name.to_string(),
            unit_cents,
            on_hand: 0,
        });
        item.on_hand += qty;
    }

    pub fn item(&self, sku: &str) -> Option<&Item> {
        self.items.get(sku)
    }

    /// Items in SKU order, `per_page` at a time. Pages past the end are empty.
    pub fn page(&self, page: usize, per_page: usize) -> Vec<&Item> {
        let items: Vec<&Item> = self.items.values().collect();
        let start = page * per_page;
        items[start..start + per_page].to_vec()
    }

    /// Units on hand minus units in active holds. Call `expire` first so
    /// expired holds are not counted.
    pub fn available(&self, sku: &str) -> Result<u32, Error> {
        let item = self
            .items
            .get(sku)
            .ok_or_else(|| Error::UnknownSku(sku.to_string()))?;
        let held = self.held.get(sku).copied().unwrap_or(0);
        Ok(item.on_hand - held)
    }

    /// Sets `qty` units aside until `now + ttl`.
    pub fn hold(&mut self, sku: &str, qty: u32, now: u64, ttl: u64) -> Result<u64, Error> {
        self.expire(now);
        let available = self.available(sku)?;
        if qty > available {
            return Err(Error::NotEnough {
                sku: sku.to_string(),
                wanted: qty,
                available,
            });
        }
        let id = self.holds.len() as u64 + 1;
        self.holds.insert(
            id,
            Hold {
                id,
                sku: sku.to_string(),
                qty,
                expires_at: now.saturating_add(ttl),
            },
        );
        *self.held.entry(sku.to_string()).or_insert(0) += qty;
        Ok(id)
    }

    /// Places one hold per line, all or nothing.
    pub fn hold_all(&mut self, lines: &[(&str, u32)], now: u64, ttl: u64) -> Result<Vec<u64>, Error> {
        let mut ids = Vec::with_capacity(lines.len());
        for (sku, qty) in lines {
            ids.push(self.hold(sku, *qty, now, ttl)?);
        }
        Ok(ids)
    }

    /// Cancels a hold.
    pub fn release(&mut self, id: u64) -> Result<(), Error> {
        self.holds.remove(&id).map(|_| ()).ok_or(Error::UnknownHold(id))
    }

    /// Turns an active hold into a sale and returns its price in cents.
    pub fn commit(&mut self, id: u64, now: u64) -> Result<u64, Error> {
        let hold = self.holds.remove(&id).ok_or(Error::UnknownHold(id))?;
        if let Some(held) = self.held.get_mut(&hold.sku) {
            *held -= hold.qty;
        }
        if hold.is_expired(now) {
            return Err(Error::Expired(id));
        }
        let item = self.items.get_mut(&hold.sku).expect("held items exist");
        item.on_hand -= hold.qty;
        Ok(u64::from(item.unit_cents) * u64::from(hold.qty))
    }

    /// Price in cents of buying `qty` of each SKU, or `None` if a SKU is unknown.
    pub fn quote(&self, lines: &[(&str, u32)]) -> Option<u64> {
        let mut total: u64 = 0;
        for (sku, qty) in lines {
            let item = self.items.get(*sku)?;
            total += u64::from(item.unit_cents * qty);
        }
        Some(total)
    }

    /// Drops expired holds and returns how many were dropped.
    pub fn expire(&mut self, now: u64) -> usize {
        let before = self.holds.len();
        let held = &mut self.held;
        self.holds.retain(|_, hold| {
            if hold.is_expired(now) {
                if let Some(units) = held.get_mut(&hold.sku) {
                    *units -= hold.qty;
                }
                false
            } else {
                true
            }
        });
        before - self.holds.len()
    }
}

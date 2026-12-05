//! An in-memory ledger shared between threads.
//!
//! Each account has its own lock, so transfers between unrelated accounts
//! do not wait for each other.

use std::fmt;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferError {
    NoSuchAccount(usize),
    SameAccount,
    NotPositive,
    InsufficientFunds { available: i64 },
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransferError::NoSuchAccount(id) => write!(f, "no account {id}"),
            TransferError::SameAccount => write!(f, "source and destination are the same"),
            TransferError::NotPositive => write!(f, "amount must be positive"),
            TransferError::InsufficientFunds { available } => {
                write!(f, "insufficient funds: {available} available")
            }
        }
    }
}

impl std::error::Error for TransferError {}

type Hook = Box<dyn Fn(usize) + Send + Sync>;

pub struct Ledger {
    accounts: Vec<Mutex<i64>>,
    debit_hook: Option<Hook>,
}

impl Ledger {
    pub fn new(balances: &[i64]) -> Ledger {
        Ledger {
            accounts: balances.iter().map(|&b| Mutex::new(b)).collect(),
            debit_hook: None,
        }
    }

    /// Installs a function that every successful transfer calls with the
    /// source account, while that account is locked and before it is
    /// debited. Failed transfers do not call it. Used for auditing and tests.
    pub fn set_debit_hook(&mut self, hook: impl Fn(usize) + Send + Sync + 'static) {
        self.debit_hook = Some(Box::new(hook));
    }

    pub fn len(&self) -> usize {
        self.accounts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    pub fn balance(&self, account: usize) -> Option<i64> {
        self.accounts.get(account).map(|a| *a.lock().unwrap())
    }

    /// Moves `amount` from one account to another. Balances never go negative.
    pub fn transfer(&self, from: usize, to: usize, amount: i64) -> Result<(), TransferError> {
        if from >= self.accounts.len() {
            return Err(TransferError::NoSuchAccount(from));
        }
        if to >= self.accounts.len() {
            return Err(TransferError::NoSuchAccount(to));
        }
        if from == to {
            return Err(TransferError::SameAccount);
        }
        if amount <= 0 {
            return Err(TransferError::NotPositive);
        }
        // Lock both accounts in index order, so two transfers in opposite
        // directions cannot each hold the lock the other needs.
        let (first, second) = (from.min(to), from.max(to));
        let mut low = self.accounts[first].lock().unwrap();
        let mut high = self.accounts[second].lock().unwrap();
        let (source, destination) = if from < to {
            (&mut *low, &mut *high)
        } else {
            (&mut *high, &mut *low)
        };
        if *source < amount {
            return Err(TransferError::InsufficientFunds { available: *source });
        }
        if let Some(hook) = &self.debit_hook {
            hook(from);
        }
        *source -= amount;
        *destination += amount;
        Ok(())
    }

    /// The sum of all balances, as one consistent snapshot: every account is
    /// locked, in index order, before any is read.
    pub fn total(&self) -> i64 {
        let guards: Vec<_> = self.accounts.iter().map(|a| a.lock().unwrap()).collect();
        guards.iter().map(|g| **g).sum()
    }
}

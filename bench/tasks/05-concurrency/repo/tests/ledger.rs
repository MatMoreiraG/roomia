use ledger::{Ledger, TransferError};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

#[test]
fn moves_money() {
    let ledger = Ledger::new(&[100, 5]);
    ledger.transfer(0, 1, 30).unwrap();
    assert_eq!(ledger.balance(0), Some(70));
    assert_eq!(ledger.balance(1), Some(35));
    assert_eq!(ledger.total(), 105);
}

#[test]
fn refuses_bad_transfers() {
    let ledger = Ledger::new(&[10, 0]);
    assert_eq!(ledger.transfer(0, 1, 11), Err(TransferError::InsufficientFunds { available: 10 }));
    assert_eq!(ledger.transfer(0, 0, 1), Err(TransferError::SameAccount));
    assert_eq!(ledger.transfer(0, 2, 1), Err(TransferError::NoSuchAccount(2)));
    assert_eq!(ledger.transfer(0, 1, 0), Err(TransferError::NotPositive));
}

#[test]
fn hook_runs_once_per_successful_transfer() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut ledger = Ledger::new(&[10, 0]);
    let counter = Arc::clone(&calls);
    ledger.set_debit_hook(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    ledger.transfer(0, 1, 4).unwrap();
    ledger.transfer(0, 1, 40).unwrap_err();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

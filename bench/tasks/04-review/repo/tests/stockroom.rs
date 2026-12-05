use stockroom::{Error, Stockroom};

fn room() -> Stockroom {
    let mut room = Stockroom::new();
    room.receive("A-1", "anchor", 1250, 10);
    room.receive("B-2", "buoy", 399, 4);
    room
}

#[test]
fn holds_reduce_availability() {
    let mut room = room();
    let id = room.hold("A-1", 3, 0, 60).unwrap();
    assert_eq!(room.available("A-1"), Ok(7));
    assert_eq!(room.commit(id, 10), Ok(3750));
    assert_eq!(room.available("A-1"), Ok(7));
}

#[test]
fn not_enough() {
    let mut room = room();
    assert!(matches!(room.hold("B-2", 5, 0, 60), Err(Error::NotEnough { .. })));
}

#[test]
fn batch_and_quote() {
    let mut room = room();
    let ids = room.hold_all(&[("A-1", 1), ("B-2", 2)], 0, 60).unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(room.quote(&[("A-1", 2), ("B-2", 1)]), Some(2899));
    assert_eq!(room.quote(&[("Z-9", 1)]), None);
}

#[test]
fn first_page() {
    let room = room();
    let page = room.page(0, 2);
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].sku, "A-1");
}

//! Which of the Leader tab's top cards has its dropdown open. At most one is open at a time.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopCard {
    Plan,
    MergeQueue,
}

#[derive(Debug, Default)]
pub struct Dropdown {
    open: Option<TopCard>,
}

impl Dropdown {
    pub fn open(&self) -> Option<TopCard> {
        self.open
    }

    /// A click on a card: opens its list (closing the other), or closes it when it is open. A
    /// card with nothing to list does not open.
    pub fn toggle(&mut self, card: TopCard, has_items: bool) {
        self.open = if self.open == Some(card) || !has_items {
            None
        } else {
            Some(card)
        };
    }

    /// Returns whether a list was open.
    pub fn close(&mut self) -> bool {
        self.open.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_list_at_a_time_and_none_without_items() {
        let mut dropdown = Dropdown::default();
        dropdown.toggle(TopCard::Plan, false);
        assert_eq!(dropdown.open(), None);
        dropdown.toggle(TopCard::Plan, true);
        assert_eq!(dropdown.open(), Some(TopCard::Plan));
        dropdown.toggle(TopCard::MergeQueue, true);
        assert_eq!(dropdown.open(), Some(TopCard::MergeQueue));
        dropdown.toggle(TopCard::MergeQueue, true);
        assert_eq!(dropdown.open(), None);
        assert!(!dropdown.close());
        dropdown.toggle(TopCard::Plan, true);
        // A click on a card with nothing to list still closes the open one.
        dropdown.toggle(TopCard::MergeQueue, false);
        assert_eq!(dropdown.open(), None);
        dropdown.toggle(TopCard::Plan, true);
        assert!(dropdown.close());
        assert_eq!(dropdown.open(), None);
    }
}

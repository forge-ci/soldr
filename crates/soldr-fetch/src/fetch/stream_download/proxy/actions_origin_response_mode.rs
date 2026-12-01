use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Default)]
pub struct ResponseMode(AtomicU8);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Transfer {
    Local = 1,
    Origin = 2,
}

impl ResponseMode {
    /// All ranges under this grant must commit to the same source.
    pub fn choose(&self, next: Transfer) -> bool {
        match self
            .0
            .compare_exchange(0, next as u8, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => true,
            Err(current) => current == next as u8,
        }
    }

    pub fn is_origin(&self) -> bool {
        self.0.load(Ordering::Acquire) == Transfer::Origin as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_choice_is_sticky_for_following_ranges() {
        for winner in [Transfer::Local, Transfer::Origin] {
            let state = ResponseMode::default();
            assert!(state.choose(winner));
            assert_eq!(state.is_origin(), winner == Transfer::Origin);
            assert_eq!(state.choose(Transfer::Local), winner == Transfer::Local);
            assert_eq!(state.choose(Transfer::Origin), winner == Transfer::Origin);
        }
    }
}

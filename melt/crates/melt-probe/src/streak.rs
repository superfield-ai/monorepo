//! Turn a stream of probe results into alerts. One failed run is noise. A run of them is an outage.
//! The tracker fires once when failures in a row reach the threshold, and once more when the probe recovers.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The threshold was just reached.
    Down,
    /// A success arrived while the probe was down.
    Recovered,
}

#[derive(Debug)]
pub struct Streak {
    threshold: u32,
    failures: u32,
    down: bool,
}

impl Streak {
    /// `threshold` failures in a row raise the alert. Zero alerts on the first failure, the same as one.
    pub fn new(threshold: u32) -> Streak {
        Streak {
            threshold,
            failures: 0,
            down: false,
        }
    }

    pub fn is_down(&self) -> bool {
        self.down
    }

    pub fn record(&mut self, ok: bool) -> Option<Change> {
        if ok {
            self.failures = 0;
            return std::mem::take(&mut self.down).then_some(Change::Recovered);
        }
        self.failures = self.failures.saturating_add(1);
        if !self.down && self.failures >= self.threshold {
            self.down = true;
            return Some(Change::Down);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_fires_once_at_the_threshold_and_once_on_recovery() {
        let mut s = Streak::new(3);
        let seq: Vec<_> = [false, false, false, false, false, true, true]
            .iter()
            .map(|ok| s.record(*ok))
            .collect();
        assert_eq!(
            seq,
            vec![
                None,
                None,
                Some(Change::Down),
                None,
                None,
                Some(Change::Recovered),
                None
            ]
        );
        assert!(!s.is_down());
    }

    #[test]
    fn a_success_resets_the_count() {
        let mut s = Streak::new(3);
        for ok in [false, false, true, false, false] {
            assert_eq!(s.record(ok), None);
        }
        assert_eq!(s.record(false), Some(Change::Down));
        assert!(s.is_down());
    }

    #[test]
    fn a_zero_threshold_still_alerts_on_the_first_failure() {
        assert_eq!(Streak::new(0).record(false), Some(Change::Down));
    }

    #[test]
    fn a_success_while_up_says_nothing() {
        assert_eq!(Streak::new(2).record(true), None);
    }
}

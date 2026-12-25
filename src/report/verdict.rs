//! Judging measured throughput against what the user expected.

use std::fmt;

use colored::Colorize as _;

/// Order statistics of repeated measurements of one direction, in Mbps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spread {
    pub min: f64,
    pub q1: f64,
    pub median: f64,
    pub q3: f64,
    pub max: f64,
}

impl Spread {
    /// `None` when there are no measurements.
    pub fn of(values: &[f64]) -> Option<Self> {
        let mut sorted = values.to_vec();
        sorted.sort_unstable_by(f64::total_cmp);
        let last = sorted.len().checked_sub(1)?;
        // Linear interpolation between the closest ranks.
        let at = |q: f64| {
            let rank = q * last as f64;
            let (below, above) = (sorted[rank.floor() as usize], sorted[rank.ceil() as usize]);
            below + (above - below) * rank.fract()
        };
        Some(Self {
            min: sorted[0],
            q1: at(0.25),
            median: at(0.5),
            q3: at(0.75),
            max: sorted[last],
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VerdictOutcome {
    Pass,
    /// The runs straddle the threshold: noise is as big as the question.
    Inconclusive,
    Fail,
}

impl VerdictOutcome {
    /// Process exit code. 1 is left for "the test could not run".
    pub fn exit_code(self) -> u8 {
        match self {
            VerdictOutcome::Pass => 0,
            VerdictOutcome::Fail => 2,
            VerdictOutcome::Inconclusive => 3,
        }
    }
}

/// One direction's verdict.
#[derive(Debug, Clone, Copy)]
pub struct Verdict {
    pub direction: &'static str,
    pub spread: Spread,
    pub expected: f64,
    pub threshold: f64,
    pub outcome: VerdictOutcome,
}

impl Verdict {
    /// Pass when at least three quarters of the runs reach `expected` less
    /// `tolerance` percent, fail when at most a quarter do.
    pub fn judge(direction: &'static str, spread: Spread, expected: f64, tolerance: f64) -> Self {
        let threshold = expected * (1.0 - tolerance / 100.0);
        let outcome = if spread.q1 >= threshold {
            VerdictOutcome::Pass
        } else if spread.q3 < threshold {
            VerdictOutcome::Fail
        } else {
            VerdictOutcome::Inconclusive
        };
        Self {
            direction,
            spread,
            expected,
            threshold,
            outcome,
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let outcome = match self.outcome {
            VerdictOutcome::Pass => "PASS".green(),
            VerdictOutcome::Fail => "FAIL".red(),
            VerdictOutcome::Inconclusive => "INCONCLUSIVE".yellow(),
        };
        write!(
            f,
            "{} {}: {:.1} Mbps, {:.0}% of the expected {} Mbps (needs {:.1})",
            outcome.bold(),
            self.direction,
            self.spread.median,
            100.0 * self.spread.median / self.expected,
            self.expected,
            self.threshold,
        )?;
        if self.outcome == VerdictOutcome::Inconclusive {
            write!(
                f,
                "; runs landed on both sides, so repeat more or run longer"
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(values: &[f64]) -> VerdictOutcome {
        // Threshold: 90.
        Verdict::judge("Download", Spread::of(values).unwrap(), 100.0, 10.0).outcome
    }

    #[test]
    fn spread_interpolates() {
        let s = Spread::of(&[4.0, 1.0, 3.0, 2.0]).unwrap();
        assert_eq!((s.min, s.median, s.max), (1.0, 2.5, 4.0));
        assert_eq!((s.q1, s.q3), (1.75, 3.25));
        assert_eq!(Spread::of(&[]), None);
    }

    #[test]
    fn judges_the_bulk_of_the_runs_not_the_outliers() {
        assert_eq!(outcome(&[95.0]), VerdictOutcome::Pass);
        assert_eq!(outcome(&[80.0]), VerdictOutcome::Fail);
        // One bad run out of five is noise in either direction.
        assert_eq!(
            outcome(&[95.0, 94.0, 20.0, 96.0, 95.0]),
            VerdictOutcome::Pass
        );
        assert_eq!(
            outcome(&[60.0, 61.0, 95.0, 59.0, 62.0]),
            VerdictOutcome::Fail
        );
        assert_eq!(
            outcome(&[95.0, 80.0, 94.0, 81.0]),
            VerdictOutcome::Inconclusive
        );
    }

    #[test]
    fn worst_outcome_sorts_last() {
        assert!(
            VerdictOutcome::Pass < VerdictOutcome::Inconclusive
                && VerdictOutcome::Inconclusive < VerdictOutcome::Fail
        );
    }
}

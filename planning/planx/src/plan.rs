use itertools::Itertools;
use std::io::Write;
use std::{fmt::Display, path::Path};

use crate::{ActionRef, Message, Object, RealValue, Res, errors::*, precision::NumericPrecision};

type Instant = RealValue;
type Duration = RealValue;

/// A solution plan to a [`Model`](crate::Model).
#[derive(Clone)]
pub struct SolutionPlan {
    /// Operations of the plan, without a guaranteed order.
    pub operations: Vec<Operation>,
    /// Values the plan has for the metrics defined in the model.
    pub metrics: Vec<RealValue>,
}

impl SolutionPlan {
    /// Creates an empty plan.
    pub fn empty() -> Self {
        SolutionPlan {
            operations: vec![],
            metrics: vec![],
        }
    }

    /// Returns the minimal required temporal precision for this plan.
    pub fn required_time_precision(&self) -> NumericPrecision {
        let mut prec = NumericPrecision::INTEGER;
        for op in &self.operations {
            prec.union(NumericPrecision::from_constant(op.start));
            prec.union(NumericPrecision::from_constant(op.duration));
        }
        prec
    }

    /// Returns true if all start times and durations can be written exactly as decimal numbers,
    /// as required by the PDDL plan format.
    pub fn has_decimal_times(&self) -> bool {
        self.operations
            .iter()
            .all(|op| op.start.is_decimal() && op.duration.is_decimal())
    }

    /// Returns an approximation of this plan where all start times and durations can be written exactly
    /// as decimal numbers (as required by the PDDL plan format), with at most `decimals` digits after the
    /// decimal point for the values that had to be approximated.
    ///
    /// The time points (start and end of each operation) that are not decimal numbers are rounded to the
    /// closest decimal number and the durations recomputed from them. Since the rounding is monotone,
    /// simultaneous events remain simultaneous. An error is returned if two events that are ordered in
    /// this plan would not be anymore (which may happen if `decimals` is too small).
    ///
    /// The approximated plan is in general *not* a valid plan of the model (e.g. a duration may no
    /// longer match its constraint exactly), but it is within `10^-decimals` of this one.
    pub fn with_decimal_times(&self, decimals: u32) -> Res<SolutionPlan> {
        let approx = |value: RealValue| -> Res<RealValue> {
            if value.is_decimal() {
                Ok(value)
            } else {
                value.round_to_decimals(decimals).ok_or_else(|| {
                    Message::error(format!(
                        "Cannot approximate {value} with {decimals} decimals (overflow)"
                    ))
                })
            }
        };
        // all time points of the plan, as (exact, approximated)
        let mut timepoints = Vec::with_capacity(self.operations.len() * 2);
        let mut operations = Vec::with_capacity(self.operations.len());
        for op in &self.operations {
            let end = op
                .start
                .checked_add(op.duration)
                .ok_or_else(|| Message::error(format!("Overflow when computing the end of {op}")))?;
            let mut op = op.clone();
            if !op.start.is_decimal() || !op.duration.is_decimal() {
                let approx_start = approx(op.start)?;
                let approx_end = approx(end)?;
                timepoints.push((op.start, approx_start));
                timepoints.push((end, approx_end));
                op.start = approx_start;
                op.duration = approx_end
                    .checked_add(-approx_start)
                    .ok_or_else(|| Message::error(format!("Overflow when approximating the duration of {op}")))?;
            } else {
                timepoints.push((op.start, op.start));
                timepoints.push((end, end));
            }
            operations.push(op);
        }
        // check that the approximation does not change the order of events
        timepoints.sort();
        for pair in timepoints.windows(2) {
            let ((exact1, approx1), (exact2, approx2)) = (pair[0], pair[1]);
            let order_preserved = if exact1 == exact2 {
                approx1 == approx2
            } else {
                approx1 < approx2
            };
            if !order_preserved {
                return Err(Message::error(format!(
                    "Cannot approximate the plan with {decimals} decimals without changing the order of its events \
                     ({exact1} becomes {approx1} and {exact2} becomes {approx2}). Use more decimals."
                )));
            }
        }
        Ok(SolutionPlan {
            operations,
            metrics: self.metrics.clone(),
        })
    }

    /// Write the plan to a file if the option contains a file path.
    /// This is no-op if the option is empty
    pub fn write_to_file<File: AsRef<Path>>(&self, out_file: Option<File>) -> Res<()> {
        if let Some(path) = out_file {
            let path = path.as_ref();
            let mut file = std::fs::File::create(path)
                .map_err(Message::from)
                .title(format!("Cannot create output file {}", path.display()))?;
            writeln!(file, "{self}")
                .map_err(Message::from)
                .title(format!("Cannot write output file {}", path.display()))?;
        }
        Ok(())
    }
}

impl Display for SolutionPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            self.operations.iter().sorted_by_key(|op| op.start).format("\n")
        )?;
        if !self.metrics.is_empty() {
            write!(f, "\n; objective: {}", self.metrics.iter().format(" -- "))?;
        }
        Ok(())
    }
}

/// An operation in a plan, typically a grounding of an action.
#[derive(Debug, Clone)]
pub struct Operation {
    pub start: Instant,
    pub duration: Duration,
    pub action_ref: ActionRef,
    pub arguments: Vec<Object>,
    pub span: Option<Span>,
}

impl Display for Operation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:>4}: ({}{}{}) [{}]",
            self.start,
            self.action_ref,
            if self.arguments.is_empty() { "" } else { " " },
            self.arguments.iter().format(" "),
            self.duration
        )
    }
}

impl Spanned for Operation {
    fn span(&self) -> Option<&Span> {
        self.span.as_ref()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn op(name: &str, start: RealValue, duration: RealValue) -> Operation {
        Operation {
            start,
            duration,
            action_ref: name.into(),
            arguments: vec![],
            span: None,
        }
    }
    fn plan(ops: Vec<Operation>) -> SolutionPlan {
        SolutionPlan {
            operations: ops,
            metrics: vec![],
        }
    }
    fn r(numer: i64, denom: i64) -> RealValue {
        RealValue::new(numer, denom)
    }

    #[test]
    fn decimal_plans_are_unchanged() {
        let p = plan(vec![op("a", r(0, 1), r(1, 500)), op("b", r(1, 500), r(43, 1))]);
        assert!(p.has_decimal_times());
        let approx = p.with_decimal_times(3).unwrap();
        assert_eq!(approx.to_string(), p.to_string());
    }

    #[test]
    fn non_decimal_times_are_rounded() {
        // from ipc-2002/depots-time-automatic (time scale 72)
        let p = plan(vec![
            op("load", r(349, 8), r(11, 9)), // [43.625, 3229/72]
            op("drop", r(1615, 36), r(1, 1)),
            op("unload", r(1615, 36), r(86, 9)),
            op("lift", r(349, 8), r(89, 72)), // ends exactly when `drop` and `unload` start
        ]);
        assert!(!p.has_decimal_times());
        let approx = p.with_decimal_times(9).unwrap();
        assert!(approx.has_decimal_times());
        assert_eq!(
            approx.to_string(),
            "43.625: (load) [1.222222222]\n43.625: (lift) [1.236111111]\n\
             44.861111111: (drop) [1]\n44.861111111: (unload) [9.555555556]"
        );
        let end = |op: &Operation| op.start + op.duration;
        let ops = &approx.operations;
        // simultaneous events remain simultaneous
        assert_eq!(end(&ops[3]), ops[1].start);
        assert_eq!(ops[1].start, ops[2].start);
        // all time points are within 10^-9 of the original ones
        let close = |a: RealValue, b: RealValue| {
            let eps = r(1, 1_000_000_000);
            a - b <= eps && b - a <= eps
        };
        for (a, b) in p.operations.iter().zip(&approx.operations) {
            assert!(close(a.start, b.start));
            assert!(close(end(a), end(b)));
        }
    }

    #[test]
    fn simultaneous_events_remain_simultaneous() {
        // `a` ends exactly when `b` starts. Rounding the start and the duration of `a` independently
        // would give 0.333 + 0.333 = 0.666, while `b` starts at 0.667.
        let p = plan(vec![op("a", r(1, 3), r(1, 3)), op("b", r(2, 3), r(1, 1))]);
        let approx = p.with_decimal_times(3).unwrap();
        let (a, b) = (&approx.operations[0], &approx.operations[1]);
        assert_eq!(a.start, r(333, 1000));
        assert_eq!(a.start + a.duration, b.start);
        assert_eq!(b.start, r(667, 1000));
    }

    #[test]
    fn order_of_events_must_be_preserved() {
        // `b` starts 1/36 after `a`: with one decimal, both round to 0.5
        let p = plan(vec![op("a", r(1, 2), r(1, 1)), op("b", r(19, 36), r(1, 1))]);
        assert!(p.with_decimal_times(1).is_err());
        assert!(p.with_decimal_times(2).is_ok());
    }
}

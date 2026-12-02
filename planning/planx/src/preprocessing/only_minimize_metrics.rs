//! Conversion of maximization metrics into minimization ones, so that the model only has minimization metrics.
//!
//! Each metric `maximize e` is replaced by `minimize (- e)`.

use std::sync::Arc;

use itertools::Itertools;
use smallvec::smallvec;

use crate::{preprocessing::Transformation, *};

/// Replaces all maximization metrics by minimization ones, so that the model only has minimization metrics
/// (see the module documentation).
pub fn only_minimize_metrics(model: &mut Model) -> Res<()> {
    if !model.metrics.iter().any(|m| matches!(m, Metric::Maximize(_))) {
        return Ok(());
    }
    let mut negated = Vec::with_capacity(model.metrics.len());
    for metric in &mut model.metrics {
        match *metric {
            Metric::Minimize(_) => negated.push(false),
            Metric::Maximize(expr) => {
                let negation = model.env.intern(Expr::App(Fun::Minus, smallvec![expr]), None)?;
                *metric = Metric::Minimize(negation);
                negated.push(true);
            }
        }
    }
    model.transformations.push(Arc::new(NegatedMetrics { negated }));
    Ok(())
}

/// Denotes that some metrics of the model were negated (to turn a maximization into a minimization).
struct NegatedMetrics {
    /// For each metric, true if it was negated.
    negated: Vec<bool>,
}

impl NegatedMetrics {
    /// Negates the value of all metrics that were negated in the model.
    /// The operation is its own inverse, so it is used both to apply and revert the transformation.
    fn negate(&self, mut plan: SolutionPlan) -> Res<SolutionPlan> {
        if plan.metrics.len() != self.negated.len() {
            return Message::error(format!(
                "The plan has {} metrics but we expected {}",
                plan.metrics.len(),
                self.negated.len()
            ))
            .failed();
        }
        for (metric, &negated) in plan.metrics.iter_mut().zip_eq(&self.negated) {
            if negated {
                *metric = -*metric;
            }
        }
        Ok(plan)
    }
}

impl Transformation for NegatedMetrics {
    fn describe(&self) -> String {
        format!(
            "Maximization metrics turned into minimization ones (negated metrics: {})",
            self.negated.iter().positions(|&n| n).format(", ")
        )
    }

    fn apply(&self, plan: SolutionPlan) -> Res<SolutionPlan> {
        if plan.metrics.is_empty() {
            // input plans (e.g. parsed from a file) do not have any metric value
            return Ok(plan);
        }
        self.negate(plan)
    }

    fn revert(&self, plan: SolutionPlan) -> Res<SolutionPlan> {
        self.negate(plan)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::pddl::{self, input::Input};

    const DOMAIN: &str = "(define (domain reward)
        (:requirements :strips :numeric-fluents)
        (:predicates (p))
        (:functions (reward) (cost))
        (:action a :parameters () :precondition () :effect (and (p) (increase (reward) 3) (increase (cost) 1))))";

    fn model(metric: &str) -> Model {
        let problem = format!(
            "(define (problem reward1) (:domain reward)
                (:init (= (reward) 0) (= (cost) 0)) (:goal (p)) (:metric {metric}))"
        );
        let domain = pddl::parse_pddl_domain(Input::from_string(DOMAIN)).unwrap();
        let problem = pddl::parse_pddl_problem(Input::from_string(problem)).unwrap();
        pddl::build_model(&domain, &problem).unwrap()
    }

    fn plan_with_metric(value: i64) -> SolutionPlan {
        SolutionPlan {
            operations: vec![],
            metrics: vec![RealValue::from_integer(value)],
        }
    }

    #[test]
    fn maximization_is_negated() {
        let mut m = model("maximize (reward)");
        only_minimize_metrics(&mut m).unwrap();
        assert_eq!(m.metrics.len(), 1);
        let Metric::Minimize(expr) = m.metrics[0] else {
            panic!("expected a minimization metric")
        };
        assert_eq!(format!("{}", &m.env / expr), "-(reward())");
        assert_eq!(m.transformations.len(), 1);
        let tr = &m.transformations[0];
        // the minimized value of the transformed model is the negation of the reward
        assert_eq!(
            tr.revert(plan_with_metric(-3)).unwrap().metrics,
            vec![RealValue::from_integer(3)]
        );
        assert_eq!(
            tr.apply(plan_with_metric(3)).unwrap().metrics,
            vec![RealValue::from_integer(-3)]
        );
        // a plan with a different number of metrics is an error, except for input plans without metrics
        assert!(tr.revert(SolutionPlan::empty()).is_err());
        assert!(tr.apply(SolutionPlan::empty()).unwrap().metrics.is_empty());
        let two_metrics = || SolutionPlan {
            operations: vec![],
            metrics: vec![RealValue::from_integer(1), RealValue::from_integer(1)],
        };
        assert!(tr.apply(two_metrics()).is_err());
        assert!(tr.revert(two_metrics()).is_err());
    }

    #[test]
    fn minimization_is_unchanged() {
        let mut m = model("minimize (cost)");
        let Metric::Minimize(before) = m.metrics[0] else {
            panic!()
        };
        only_minimize_metrics(&mut m).unwrap();
        let Metric::Minimize(after) = m.metrics[0] else {
            panic!()
        };
        assert_eq!(before, after);
        assert!(m.transformations.is_empty());
    }
}

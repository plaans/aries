use std::collections::HashSet;

use idmap::DirectIdMap;

use crate::{Expr, ExprId, ExprNode, Fluents, Message, Objects, Type, Types, errors::Span};

#[derive(Clone)]
pub struct Environment {
    pub types: Types,
    pub objects: Objects,
    pub fluents: Fluents,
    exprs: DirectIdMap<ExprId, ExprNode>,
    next_expr_id: u32,
    /// True if time is discrete, i.e., all timepoints and durations are integers (see [`Environment::time_type`]).
    discrete_time: bool,
}

#[derive(Copy, Clone)]
pub struct Env<'a, T> {
    pub elem: T,
    pub env: &'a Environment,
}

impl Environment {
    pub fn new(types: Types) -> Self {
        Self {
            types,
            objects: Default::default(),
            fluents: Default::default(),
            exprs: Default::default(),
            next_expr_id: 0u32,
            discrete_time: false,
        }
    }

    /// Type of temporal expressions (timepoints, durations, makespan).
    /// It is real by default and integer once time has been made discrete (see [`Environment::set_discrete_time`]).
    pub fn time_type(&self) -> Type {
        if self.discrete_time { Type::INT } else { Type::REAL }
    }

    /// Declares that all timepoints and durations are integers.
    /// Note that this does not update the type of existing expressions (see [`Environment::retype`]).
    pub(crate) fn set_discrete_time(&mut self) {
        self.discrete_time = true;
    }

    pub(super) fn get(&self, id: ExprId) -> &ExprNode {
        self.exprs.get(id).unwrap()
    }

    pub fn node<T>(&self, id: T) -> Env<'_, T> {
        self / id
    }

    pub fn intern(&mut self, expr: Expr, span: impl Into<Option<Span>>) -> Result<ExprId, Message> {
        let tpe = expr.tpe(self)?;
        let id = ExprId(self.next_expr_id);
        self.next_expr_id += 1;
        let res = self.exprs.insert(id, ExprNode::new(expr, tpe, span.into()));
        debug_assert!(res.is_none());
        Ok(id)
    }

    /// Replaces an already interned expression (with id `expr_id`) by another one (`expr`). No new id is created.
    pub(crate) fn replace(
        &mut self,
        expr_id: ExprId,
        expr: Expr,
        span: impl Into<Option<Span>>,
    ) -> Result<(), Message> {
        let tpe = expr.tpe(self)?;
        let entry = self.exprs.get_mut(expr_id).unwrap();
        *entry = ExprNode::new(expr, tpe, span.into());
        Ok(())
    }

    /// Recomputes the type of the given expressions and of all their sub-expressions.
    /// This is necessary when the type of some of their components (fluents, time) has changed,
    /// as the type of each expression is computed once, when it is interned.
    pub(crate) fn retype(&mut self, roots: impl IntoIterator<Item = ExprId>) -> Result<(), Message> {
        let mut retyped = HashSet::new();
        for root in roots {
            self.retype_rec(root, &mut retyped)?;
        }
        Ok(())
    }

    fn retype_rec(&mut self, expr_id: ExprId, retyped: &mut HashSet<ExprId>) -> Result<(), Message> {
        if !retyped.insert(expr_id) {
            return Ok(());
        }
        // sub-expressions must be retyped first, as the type of an expression depends on the one of its arguments
        for child in crate::preprocessing::analysis::children(expr_id, self) {
            self.retype_rec(child, retyped)?;
        }
        let tpe = self.get(expr_id).expr().tpe(self)?;
        self.exprs.get_mut(expr_id).unwrap().set_tpe(tpe);
        Ok(())
    }
}

impl<'a, T> std::ops::Div<T> for &'a Environment {
    type Output = Env<'a, T>;

    fn div(self, rhs: T) -> Self::Output {
        Env { elem: rhs, env: self }
    }
}

impl<'a, T> std::ops::Div<T> for &'a mut Environment {
    type Output = Env<'a, T>;

    fn div(self, rhs: T) -> Self::Output {
        Env { elem: rhs, env: self }
    }
}

/// Specialization of [`format_section`] for top level elements
pub(crate) fn fstop<'a, T: 'a>(
    f: &mut std::fmt::Formatter<'_>,
    name: &str,
    free_line_between: bool,
    xs: impl IntoIterator<Item = T>,
    env: &'a Environment,
) -> std::fmt::Result
where
    Env<'a, T>: std::fmt::Display,
{
    format_section(f, name, 0, true, free_line_between, xs, env)
}

/// Specialization of [`format_section`] for nested elements
pub(crate) fn fs<'a, T: 'a>(
    f: &mut std::fmt::Formatter<'_>,
    name: &str,
    xs: impl IntoIterator<Item = T>,
    env: &'a Environment,
) -> std::fmt::Result
where
    Env<'a, T>: std::fmt::Display,
{
    format_section(f, name, 2, false, false, xs, env)
}

pub(crate) const INDENT: &str = "    ";

/// Helper function to format a section with a list of elements.
/// Each of the elements must be displayed when wrapper in [`Env`].
/// If there is no element the section is ommited
///
/// ```txt
///    name:
///      elem1
///      elem2
/// ```
pub(crate) fn format_section<'a, T: 'a>(
    f: &mut std::fmt::Formatter<'_>,
    name: &str,
    indent: usize,
    free_line_before: bool,
    free_line_between: bool,
    xs: impl IntoIterator<Item = T>,
    env: &'a Environment,
) -> std::fmt::Result
where
    Env<'a, T>: std::fmt::Display,
{
    let xs = xs.into_iter();
    let mut is_first = true;
    for x in xs {
        if is_first {
            if free_line_before {
                writeln!(f)?;
            }
            write!(f, "\n{}{name}", INDENT.repeat(indent))?;
            is_first = false;
        } else if free_line_between {
            writeln!(f)?;
        }
        let x = env / x;
        write!(f, "\n{}{}", INDENT.repeat(indent + 1), x)?;
    }
    Ok(())
}

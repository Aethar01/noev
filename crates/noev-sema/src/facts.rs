//! Linear integer facts, and proofs that array indices differ or are in range
//! (`spec/ownership.md` §10).
//!
//! Indices are linear forms: integer variables times constants, plus a constant. A variable
//! is a local or a size parameter, whose value is fixed in each copy of a generic function.
//! Facts come from loop bounds, `if` conditions and `assert`. Proofs use difference constraints
//! (`v - w ≤ c`) and shortest paths between them, the standard technique for removing bounds
//! checks.

use noev_syntax::ast::{Ast, BinaryOp, ExprId, ExprKind, UnaryOp};

use crate::check::{LocalId, Res, Typed};
use crate::ty::{Ty, Types};

/// A variable of a linear form. Sizes sort first, so forms read `N - 1 - i`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Var {
    /// A size parameter, `N` of `const N: Int`.
    Size(Ty),
    /// An `Int` local.
    Local(LocalId),
}

/// `Σ coefficient × variable + constant`, with terms sorted by variable and no zero
/// coefficients, so equal forms compare equal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Linear {
    terms: Vec<(Var, i64)>,
    constant: i64,
}

impl Linear {
    fn constant(value: i64) -> Self {
        Linear {
            terms: Vec::new(),
            constant: value,
        }
    }

    fn var(var: Var) -> Self {
        Linear {
            terms: vec![(var, 1)],
            constant: 0,
        }
    }

    /// The constant value, if the form has no variables.
    pub fn as_constant(&self) -> Option<i64> {
        self.terms.is_empty().then_some(self.constant)
    }

    /// The variables and their coefficients, sorted by variable.
    pub fn terms(&self) -> &[(Var, i64)] {
        &self.terms
    }

    /// The constant part.
    pub fn constant_part(&self) -> i64 {
        self.constant
    }

    /// Whether `local` appears in the form.
    pub fn mentions(&self, local: LocalId) -> bool {
        self.terms.iter().any(|&(v, _)| v == Var::Local(local))
    }

    fn scale(&self, k: i64) -> Option<Self> {
        if k == 0 {
            return Some(Linear::constant(0));
        }
        let terms = self
            .terms
            .iter()
            .map(|&(l, c)| c.checked_mul(k).map(|c| (l, c)))
            .collect::<Option<_>>()?;
        Some(Linear {
            terms,
            constant: self.constant.checked_mul(k)?,
        })
    }

    fn add(&self, other: &Linear) -> Option<Self> {
        let mut terms = self.terms.clone();
        for &(local, coeff) in &other.terms {
            match terms.binary_search_by_key(&local, |&(l, _)| l) {
                Ok(i) => {
                    terms[i].1 = terms[i].1.checked_add(coeff)?;
                    if terms[i].1 == 0 {
                        terms.remove(i);
                    }
                }
                Err(i) => terms.insert(i, (local, coeff)),
            }
        }
        Some(Linear {
            terms,
            constant: self.constant.checked_add(other.constant)?,
        })
    }

    fn sub(&self, other: &Linear) -> Option<Self> {
        self.add(&other.scale(-1)?)
    }

    fn neg(&self) -> Option<Self> {
        self.scale(-1)
    }
}

/// The form of a constant.
pub fn constant_form(value: i64) -> Linear {
    Linear::constant(value)
}

/// The form of a size: a size parameter, or a sum of them (`N + 1`, `N - M`). `None` if it
/// does not fit.
pub fn size_form(types: &Types, size: Ty) -> Option<Linear> {
    let (constant, terms) = types.size_parts(size)?;
    let mut form = Linear::constant(constant);
    for (p, k) in terms {
        form = form.add(&Linear::var(Var::Size(p)).scale(k)?)?;
    }
    Some(form)
}

/// The form of `size` with the size parameters `from` replaced by the sizes `to`: what a
/// callee's `N - 1` or `N - M` is at a call. `None` if it does not fit.
pub fn size_form_in(types: &Types, size: Ty, from: &[Ty], to: &[Ty]) -> Option<Linear> {
    use crate::ty::TyKind;
    match types.kind(size) {
        &TyKind::Size(n) => Some(Linear::constant(i64::try_from(n).ok()?)),
        TyKind::Param(_) => match from.iter().position(|&q| q == size) {
            Some(i) => size_form(types, *to.get(i)?),
            None => Some(Linear::var(Var::Size(size))),
        },
        TyKind::SizeSum { constant, terms } => {
            let mut form = Linear::constant(*constant);
            for &(p, k) in terms.iter() {
                let part = size_form_in(types, p, from, to)?;
                form = form.add(&part.scale(k)?)?;
            }
            Some(form)
        }
        &TyKind::SizeOp { mul, lhs, rhs } => {
            let l = size_form_in(types, lhs, from, to)?;
            let r = size_form_in(types, rhs, from, to)?;
            if let (Some(lc), Some(rc)) = (l.as_constant(), r.as_constant()) {
                return if mul {
                    lc.checked_mul(rc).map(Linear::constant)
                } else if rc > 0 {
                    Some(Linear::constant(lc / rc))
                } else {
                    None
                };
            }
            if mul {
                if let Some(lc) = l.as_constant() {
                    return r.scale(lc);
                }
                if let Some(rc) = r.as_constant() {
                    return l.scale(rc);
                }
            } else if let Some(rc) = r.as_constant()
                && rc > 0
                && l.constant % rc == 0
                && l.terms.iter().all(|&(_, k)| k % rc == 0)
            {
                return Some(Linear {
                    terms: l.terms.iter().map(|&(v, k)| (v, k / rc)).collect(),
                    constant: l.constant / rc,
                });
            }
            Some(Linear::var(Var::Size(size)))
        }
        _ => None,
    }
}

/// Whether the facts prove `form ≥ 0`.
pub fn at_least_zero(facts: &[Fact], form: &Linear) -> bool {
    match form.as_constant() {
        Some(c) => c >= 0,
        None => below(facts, &Linear::constant(-1), form),
    }
}

/// The fact `form ≥ 0`, as a function knows of the sizes its signature subtracts in.
pub fn assume_at_least_zero(form: &Linear) -> Option<Fact> {
    Some(Fact::NonPositive(Linear::constant(0).sub(form)?))
}

/// The linear form of an integer expression, if it has one.
pub fn linear(ast: &Ast, typed: &Typed, id: ExprId) -> Option<Linear> {
    match ast.expr(id).kind {
        ExprKind::Int(value) => Some(Linear::constant(i64::try_from(value).ok()?)),
        ExprKind::Name(_) | ExprKind::Path(_) => match typed.res[id.index()] {
            Res::Local(local) if typed.local(local).ty == Ty::INT => {
                Some(Linear::var(Var::Local(local)))
            }
            Res::Size(size) => Some(Linear::var(Var::Size(size))),
            Res::Const(item) => typed
                .consts
                .get(&item)
                .and_then(|c| c.int_val)
                .map(Linear::constant),
            _ => None,
        },
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => linear(ast, typed, operand)?.neg(),
        ExprKind::Binary { op, lhs, rhs } => {
            let (a, b) = (linear(ast, typed, lhs)?, linear(ast, typed, rhs)?);
            match op {
                BinaryOp::Add => a.add(&b),
                BinaryOp::Sub => a.sub(&b),
                BinaryOp::Mul => match (a.as_constant(), b.as_constant()) {
                    (Some(k), _) => b.scale(k),
                    (_, Some(k)) => a.scale(k),
                    _ => {
                        let sa = linear_as_size(&typed.types, &a)?;
                        let sb = linear_as_size(&typed.types, &b)?;
                        let (l, r) = if sa <= sb { (sa, sb) } else { (sb, sa) };
                        let ty = typed.types.find(&crate::ty::TyKind::SizeOp {
                            mul: true,
                            lhs: l,
                            rhs: r,
                        })?;
                        Some(Linear::var(Var::Size(ty)))
                    }
                },
                BinaryOp::Div => {
                    if let (Some(c), Some(d)) = (a.as_constant(), b.as_constant())
                        && d > 0
                    {
                        return Some(Linear::constant(c / d));
                    }
                    let sa = linear_as_size(&typed.types, &a)?;
                    let sb = linear_as_size(&typed.types, &b)?;
                    let ty = typed.types.find(&crate::ty::TyKind::SizeOp {
                        mul: false,
                        lhs: sa,
                        rhs: sb,
                    })?;
                    Some(Linear::var(Var::Size(ty)))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Maps a linear form consisting of a single size variable or non-negative constant back to
/// its interned size [`Ty`], if one exists in `types`.
fn linear_as_size(types: &Types, form: &Linear) -> Option<Ty> {
    if let Some(c) = form.as_constant() {
        let n = u64::try_from(c).ok()?;
        return types.find(&crate::ty::TyKind::Size(n));
    }
    if form.constant == 0
        && let [(Var::Size(s), 1)] = form.terms[..]
    {
        return Some(s);
    }
    None
}

/// Something known to hold at a point in the program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fact {
    /// `form ≤ 0`.
    NonPositive(Linear),
    /// `form ≠ 0`.
    NonZero(Linear),
}

impl Fact {
    /// Whether `local` appears in the fact.
    pub fn mentions(&self, local: LocalId) -> bool {
        match self {
            Fact::NonPositive(f) | Fact::NonZero(f) => f.mentions(local),
        }
    }
}

/// The facts a condition establishes: when it is true (`positive`) or false.
pub fn facts_from(ast: &Ast, typed: &Typed, cond: ExprId, positive: bool, out: &mut Vec<Fact>) {
    match ast.expr(cond).kind {
        ExprKind::Binary {
            op: BinaryOp::And,
            lhs,
            rhs,
        } if positive => {
            facts_from(ast, typed, lhs, true, out);
            facts_from(ast, typed, rhs, true, out);
        }
        ExprKind::Binary {
            op: BinaryOp::Or,
            lhs,
            rhs,
        } if !positive => {
            facts_from(ast, typed, lhs, false, out);
            facts_from(ast, typed, rhs, false, out);
        }
        ExprKind::Unary {
            op: UnaryOp::Not,
            operand,
        } => facts_from(ast, typed, operand, !positive, out),
        ExprKind::Binary { op, lhs, rhs } => {
            let (Some(l), Some(r)) = (linear(ast, typed, lhs), linear(ast, typed, rhs)) else {
                return;
            };
            let op = if positive {
                op
            } else {
                match op {
                    BinaryOp::Lt => BinaryOp::Ge,
                    BinaryOp::Le => BinaryOp::Gt,
                    BinaryOp::Gt => BinaryOp::Le,
                    BinaryOp::Ge => BinaryOp::Lt,
                    BinaryOp::Eq => BinaryOp::NotEq,
                    BinaryOp::NotEq => BinaryOp::Eq,
                    _ => return,
                }
            };
            let one = Linear::constant(1);
            let facts = match op {
                BinaryOp::Lt => vec![l.sub(&r).and_then(|d| d.add(&one)).map(Fact::NonPositive)],
                BinaryOp::Le => vec![l.sub(&r).map(Fact::NonPositive)],
                BinaryOp::Gt => vec![r.sub(&l).and_then(|d| d.add(&one)).map(Fact::NonPositive)],
                BinaryOp::Ge => vec![r.sub(&l).map(Fact::NonPositive)],
                BinaryOp::Eq => vec![
                    l.sub(&r).map(Fact::NonPositive),
                    r.sub(&l).map(Fact::NonPositive),
                ],
                BinaryOp::NotEq => vec![l.sub(&r).map(Fact::NonZero)],
                _ => return,
            };
            out.extend(facts.into_iter().flatten());
        }
        _ => {}
    }
}

/// The facts a `for v in start..end` (or `..=` when `inclusive`) loop establishes inside its body.
pub fn loop_facts(
    var: LocalId,
    start: Option<Linear>,
    end: Option<Linear>,
    inclusive: bool,
    out: &mut Vec<Fact>,
) {
    let v = Linear::var(Var::Local(var));
    if let Some(f) = start.and_then(|s| s.sub(&v)) {
        out.push(Fact::NonPositive(f));
    }
    let upper = if inclusive {
        end.and_then(|e| v.sub(&e))
    } else {
        end.and_then(|e| v.sub(&e)?.add(&Linear::constant(1)))
    };
    if let Some(f) = upper {
        out.push(Fact::NonPositive(f));
    }
}

/// Shortest paths over the difference constraints of a set of facts: `bound(u, v)` is the
/// tightest known upper bound on `v - u`. Node 0 stands for the constant zero.
struct Bounds {
    nodes: Vec<Var>,
    dist: Vec<Option<i64>>,
    /// The facts contradict each other, so the code is unreachable and anything holds.
    contradictory: bool,
}

impl Bounds {
    fn new(facts: &[Fact], extra: &[&Linear]) -> Self {
        let mut nodes: Vec<Var> = Vec::new();
        let add_node = |l: Var, nodes: &mut Vec<Var>| {
            if !nodes.contains(&l) {
                nodes.push(l);
            }
        };
        for fact in facts {
            if let Fact::NonPositive(f) = fact {
                for &(l, _) in &f.terms {
                    add_node(l, &mut nodes);
                }
            }
        }
        for f in extra {
            for &(l, _) in &f.terms {
                add_node(l, &mut nodes);
            }
        }
        let n = nodes.len() + 1;
        let mut bounds = Bounds {
            nodes,
            dist: vec![None; n * n],
            contradictory: false,
        };
        for i in 0..n {
            bounds.dist[i * n + i] = Some(0);
        }
        // A size is never negative: `0 - N ≤ 0`.
        for (i, &v) in bounds.nodes.iter().enumerate() {
            if matches!(v, Var::Size(_)) {
                bounds.dist[(i + 1) * n] = Some(0);
            }
        }
        for fact in facts {
            let Fact::NonPositive(f) = fact else { continue };
            // a·v + b·w + c ≤ 0 with a, b ∈ {+1, −1} gives a difference constraint.
            let (from, to) = match f.terms.as_slice() {
                [(v, 1)] => (0, bounds.node(*v)),
                [(v, -1)] => (bounds.node(*v), 0),
                [(v, 1), (w, -1)] => (bounds.node(*w), bounds.node(*v)),
                [(w, -1), (v, 1)] => (bounds.node(*w), bounds.node(*v)),
                _ => continue,
            };
            // `to - from ≤ -c`.
            let Some(weight) = f.constant.checked_neg() else {
                continue;
            };
            let slot = &mut bounds.dist[from * n + to];
            *slot = Some(slot.map_or(weight, |w| w.min(weight)));
        }
        for k in 0..n {
            for i in 0..n {
                let Some(ik) = bounds.dist[i * n + k] else {
                    continue;
                };
                for j in 0..n {
                    let Some(kj) = bounds.dist[k * n + j] else {
                        continue;
                    };
                    let through = ik.saturating_add(kj);
                    let slot = &mut bounds.dist[i * n + j];
                    if slot.is_none_or(|d| through < d) {
                        *slot = Some(through);
                    }
                }
            }
        }
        bounds.contradictory = (0..n).any(|i| bounds.dist[i * n + i].is_some_and(|d| d < 0));
        bounds
    }

    fn node(&self, local: Var) -> usize {
        self.nodes
            .iter()
            .position(|&l| l == local)
            .map_or(0, |i| i + 1)
    }

    /// The tightest known upper bound on `to - from` (`None` for zero).
    fn bound(&self, from: Option<Var>, to: Option<Var>) -> Option<i64> {
        let n = self.nodes.len() + 1;
        let index = |l: Option<Var>| l.map_or(0, |l| self.node(l));
        self.dist[index(from) * n + index(to)]
    }

    /// The range of values `form` can take.
    fn interval(&self, form: &Linear) -> (Option<i64>, Option<i64>) {
        let mut lo = Some(form.constant);
        let mut hi = Some(form.constant);
        for &(var, coeff) in &form.terms {
            let var_hi = self.bound(None, Some(var));
            let var_lo = self.bound(Some(var), None).and_then(i64::checked_neg);
            let (min, max) = if coeff > 0 {
                (var_lo, var_hi)
            } else {
                (var_hi, var_lo)
            };
            lo = lo
                .zip(min)
                .and_then(|(lo, m)| lo.checked_add(m.checked_mul(coeff)?));
            hi = hi
                .zip(max)
                .and_then(|(hi, m)| hi.checked_add(m.checked_mul(coeff)?));
        }
        (lo, hi)
    }
}

/// Whether the facts prove `x ≠ y`.
pub fn differ(facts: &[Fact], x: &Linear, y: &Linear) -> bool {
    let Some(d) = x.sub(y) else { return false };
    if let Some(c) = d.as_constant() {
        return c != 0;
    }
    let negated = d.neg();
    if facts.iter().any(|f| match f {
        Fact::NonZero(g) => *g == d || Some(g) == negated.as_ref(),
        Fact::NonPositive(_) => false,
    }) {
        return true;
    }
    // d = v − w + c, where either variable may be absent.
    let (v, w) = match d.terms.as_slice() {
        [(v, 1)] => (Some(*v), None),
        [(w, -1)] => (None, Some(*w)),
        [(a, 1), (b, -1)] => (Some(*a), Some(*b)),
        [(b, -1), (a, 1)] => (Some(*a), Some(*b)),
        _ => return false,
    };
    let bounds = Bounds::new(facts, &[&d]);
    if bounds.contradictory {
        return true;
    }
    let c = d.constant;
    // d ≥ 1  ⟺  w − v ≤ c − 1;   d ≤ −1  ⟺  v − w ≤ −1 − c.
    bounds.bound(v, w).is_some_and(|b| b < c) || bounds.bound(w, v).is_some_and(|b| b <= -1 - c)
}

/// Whether the facts prove `x < y`, for an index into an array whose length is a size
/// parameter.
pub fn below(facts: &[Fact], x: &Linear, y: &Linear) -> bool {
    // x − y ≤ −1, where x − y = v − w + c and either variable may be absent.
    let Some(d) = x.sub(y) else { return false };
    if let Some(c) = d.as_constant() {
        return c <= -1;
    }
    // Direct multi-variable match: if a fact proves `terms + fc ≤ 0` and `dc ≤ fc - 1`,
    // then `terms + dc ≤ -1` (handles `j < N - K`, `j < N + M`, `0 <= 2 * N - K`, etc.).
    if facts.iter().any(|fact| match fact {
        Fact::NonPositive(f) => {
            f.terms == d.terms
                && f.constant
                    .checked_sub(1)
                    .is_some_and(|lim| d.constant <= lim)
        }
        Fact::NonZero(_) => false,
    }) {
        return true;
    }
    let bounds = Bounds::new(facts, &[&d]);
    if bounds.contradictory {
        return true;
    }
    let (v, w) = match d.terms.as_slice() {
        [(v, 1)] => (Some(*v), None),
        [(w, -1)] => (None, Some(*w)),
        [(a, 1), (b, -1)] | [(b, -1), (a, 1)] => (Some(*a), Some(*b)),
        _ => return bounds.interval(&d).1.is_some_and(|hi| hi <= -1),
    };
    // bound(w, v) is the tightest upper bound on v − w.
    bounds
        .bound(w, v)
        .and_then(|b| b.checked_add(d.constant))
        .is_some_and(|hi| hi <= -1)
}

/// Where `form` is known to lie, for bounds checks. `None` means unbounded on that side.
pub fn interval(facts: &[Fact], form: &Linear) -> (Option<i64>, Option<i64>) {
    let bounds = Bounds::new(facts, &[form]);
    if bounds.contradictory {
        return (Some(0), Some(0));
    }
    bounds.interval(form)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var(i: u32) -> Linear {
        Linear::var(Var::Local(LocalId::from_index(i as usize)))
    }

    fn c(v: i64) -> Linear {
        Linear::constant(v)
    }

    #[test]
    fn constant_differences() {
        let i = var(0);
        assert!(differ(&[], &i, &i.add(&c(1)).unwrap()));
        assert!(!differ(&[], &i, &i));
        let two_i = i.scale(2).unwrap();
        assert!(differ(&[], &two_i, &two_i.add(&c(1)).unwrap()));
    }

    #[test]
    fn loop_bounds_separate_indices() {
        let (i, j) = (var(0), var(1));
        let mut facts = Vec::new();
        // for j in i + 1..4
        loop_facts(
            LocalId::from_index(1),
            i.add(&c(1)),
            Some(c(4)),
            false,
            &mut facts,
        );
        assert!(differ(&facts, &j, &i));
        assert!(!differ(&[], &j, &i));
    }

    #[test]
    fn reversal_is_not_provable() {
        let i = var(0);
        let mut facts = Vec::new();
        loop_facts(
            LocalId::from_index(0),
            Some(c(0)),
            Some(c(4)),
            false,
            &mut facts,
        );
        let mirror = c(3).sub(&i).unwrap();
        assert!(!differ(&facts, &i, &mirror));
        facts.push(Fact::NonZero(i.sub(&mirror).unwrap()));
        assert!(differ(&facts, &i, &mirror));
        assert!(differ(&facts, &mirror, &i));
    }

    #[test]
    fn intervals() {
        let i = var(0);
        let mut facts = Vec::new();
        loop_facts(
            LocalId::from_index(0),
            Some(c(0)),
            Some(c(3)),
            false,
            &mut facts,
        );
        let form = i.scale(2).unwrap().add(&c(1)).unwrap();
        assert_eq!(interval(&facts, &form), (Some(1), Some(5)));
        assert_eq!(interval(&[], &i), (None, None));
    }

    #[test]
    fn inclusive_loop_bounds() {
        let i = var(0);
        let mut facts = Vec::new();
        loop_facts(
            LocalId::from_index(0),
            Some(c(0)),
            Some(c(3)),
            true,
            &mut facts,
        );
        assert_eq!(interval(&facts, &i), (Some(0), Some(3)));
        assert!(below(&facts, &i, &c(4)));
        assert!(!below(&facts, &i, &c(3)));
    }

    #[test]
    fn symbolic_lengths() {
        let (i, n) = (var(0), Linear::var(Var::Size(Ty::INT)));
        let mut facts = Vec::new();
        // for i in 0..n - 1: i + 1 < n, and i < n.
        loop_facts(
            LocalId::from_index(0),
            Some(c(0)),
            n.sub(&c(1)),
            false,
            &mut facts,
        );
        assert!(below(&facts, &i.add(&c(1)).unwrap(), &n));
        assert!(below(&facts, &i, &n));
        assert!(!below(&facts, &i.add(&c(2)).unwrap(), &n));
        assert!(!below(&[], &c(0), &n));
        // n - 1 - i ≥ 0, that is -1 < n - 1 - i.
        let mirror = n.sub(&c(1)).unwrap().sub(&i).unwrap();
        assert!(below(&facts, &c(-1), &mirror));
    }
}

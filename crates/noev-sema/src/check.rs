//! Name resolution and type checking.
//!
//! Runs in two passes. The first collects every struct and function and resolves their
//! signatures, so items can be used before they are declared. The second checks each function
//! body, recording what every expression is and refers to in flat tables indexed by expression
//! id ([`Typed`]), which the ownership checker reads.

use noev_syntax::ast::*;
use noev_syntax::{Applicability, Diagnostic, FxHashMap, Span, Symbol};

use crate::prelude::{self, Builtin, Math, Reversible, Sig};
use crate::resolve::{self, Binding, Entry, Found, Ns, PathError, PathWords, Scopes, Visible};
use crate::ty::{
    BIT_NOT, Kind, NEG, OPS, OpKind, StructDef, StructId, Ty, TyKind, Types, VariantDef,
    op_fn_index, op_index,
};

/// A local variable: a `let` binding, parameter, `self`, or loop variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalId(u32);

impl LocalId {
    /// The local's position in [`Typed::locals`].
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// The local at `index` in [`Typed::locals`].
    pub fn from_index(index: usize) -> Self {
        LocalId(u32::try_from(index).expect("fewer than 2³² locals"))
    }
}

/// A local variable.
#[derive(Clone, Copy, Debug)]
pub struct Local {
    /// Its name.
    pub name: Symbol,
    /// Its type.
    pub ty: Ty,
    /// Whether it was declared `let mut`.
    pub mutable: bool,
    /// Where it is declared.
    pub span: Span,
}

/// What a name or path refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Res {
    /// Not a name, or unresolved (already reported).
    #[default]
    None,
    /// A local variable.
    Local(LocalId),
    /// A built-in constant.
    Builtin(Builtin),
    /// A variant of an enum, as a value: `Basis::X`.
    Variant(StructId, u32),
    /// A size parameter, as an `Int`: `N` in `for i in 0..N`. Its value is known in each
    /// copy of the generic function.
    Size(Ty),
    /// A module-level constant (`const NAME: Type = expr`).
    Const(ItemId),
    /// An `extern "C" fn` used as a function pointer value (`spec/interop.md` §3).
    FnPtr(FnId),
}

/// Information about a module-level `const` item.
#[derive(Clone, Copy, Debug)]
pub struct ConstInfo {
    /// The constant's type (must be classical/copyable).
    pub ty: Ty,
    /// Its initialiser expression.
    pub value: ExprId,
    /// Compile-time integer value when the constant is an `Int` expression evaluable at compile time.
    pub int_val: Option<i64>,
    /// The module declaring the constant.
    pub module: ModuleId,
    /// Span of the constant's name.
    pub name_span: Span,
}

/// What a call calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Callee {
    /// A function or method in the program.
    Fn(FnId),
    /// A value of type `extern "C" fn(…) -> …` called indirectly (`spec/interop.md` §3).
    FnPtr,
    /// Calling a closure directly or through an `Fn` / `FnMut` / `FnOnce` trait bound.
    CallFn {
        /// Which function trait is invoked (`Fn`, `FnMut`, or `FnOnce`).
        kind: crate::ty::FnKind,
    },
    /// A built-in.
    Builtin(Builtin),
    /// A conversion, such as `Float(n)`.
    Convert(Ty),
    /// A conversion that can fail, such as `u8::try_from(n)`: a `Result<T, String>`.
    TryConvert(Ty),
    /// An enum variant with values, such as `Outcome::Success(b)`.
    Variant(StructId, u32),
}

/// An implicit conversion applied to an expression's value where it is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Adjust {
    /// Used as it is.
    #[default]
    None,
    /// Lent implicitly: `h(q)` means `h(mut q)` (`spec/ownership.md` §4).
    Lend {
        /// Whether it is lent for changing.
        mutable: bool,
    },
    /// A reference used as the value it refers to.
    Deref,
}

/// A trait.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TraitId(u32);

impl TraitId {
    /// The trait's position in [`Typed::traits`].
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// A trait's name and functions (`spec/types.md` §6).
#[derive(Clone, Debug)]
pub struct TraitInfo {
    /// Its name.
    pub name: Symbol,
    /// Its item.
    pub item: ItemId,
    /// `Self` in its functions: a type parameter, the first of each function's.
    pub self_param: Ty,
    /// Its own type and size parameters (`trait Oracle<const N: Int>`), after `Self` in each
    /// of its functions' parameters.
    pub params: Vec<Ty>,
    /// Defaults for trailing parameters (`trait Add<Rhs = Self>`), aligned with `params`.
    pub defaults: Vec<Option<Ty>>,
    /// Its functions, with or without default bodies.
    pub fns: Vec<FnId>,
    /// Its associated types, each with whether it must be `Copy`.
    pub assoc: Vec<(Symbol, bool)>,
}

/// An `impl` of a trait for a type.
#[derive(Clone, Debug)]
pub struct ImplInfo {
    /// The trait.
    pub trait_id: TraitId,
    /// The trait's arguments, which can mention the `impl`'s type parameters: the `4` of
    /// `impl Oracle<4> for Parity`.
    pub trait_args: Vec<Ty>,
    /// The type, which can mention the `impl`'s type parameters.
    pub self_ty: Ty,
    /// The `impl`'s type parameters: `impl<T> … for Pair<T, T>`.
    pub generics: Vec<Ty>,
    /// The functions it provides; the trait's defaults stand for the others.
    pub fns: Vec<FnId>,
    /// What it says each associated type is: `type Result = Bit`.
    pub assoc: Vec<(Symbol, Ty)>,
    /// Where it is.
    pub span: Span,
}

impl ImplInfo {
    /// Whether this `impl` is for `ty` and, if given, the trait arguments `trait_args`, with
    /// what that makes each of its type parameters (`None` for one neither fixes).
    pub fn matches(
        &self,
        types: &Types,
        ty: Ty,
        trait_args: Option<&[Ty]>,
    ) -> Option<Vec<Option<Ty>>> {
        let mut found = vec![None; self.generics.len()];
        if !types.match_params(self.self_ty, ty, &self.generics, &mut found) {
            return None;
        }
        if let Some(args) = trait_args {
            if args.len() != self.trait_args.len() {
                return None;
            }
            for (&pattern, &arg) in self.trait_args.iter().zip(args) {
                if !types.is_wildcard(arg)
                    && !types.match_params(pattern, arg, &self.generics, &mut found)
                {
                    return None;
                }
            }
        }
        Some(found)
    }
}

/// `ty` with each associated type whose base has an `impl` replaced by what the `impl` says
/// it is, as `<Qubit as Measure>::Result` is `Bit` (`spec/types.md` §6).
pub fn normalize(impls: &[ImplInfo], types: &mut Types, ty: Ty) -> Ty {
    match types.kind(ty).clone() {
        TyKind::Assoc {
            base,
            trait_index,
            args,
            name,
            copy,
        } => {
            let base = normalize(impls, types, base);
            let args: Box<[Ty]> = args.iter().map(|&a| normalize(impls, types, a)).collect();
            // Qubits measure to bits by the built-in measurement, and tuples and arrays
            // element by element.
            if Some(trait_index) == types.measure {
                if let Some(result) = types.measured(base) {
                    return result;
                }
                let part = |types: &mut Types, elem: Ty| {
                    let assoc = types.intern(TyKind::Assoc {
                        base: elem,
                        trait_index,
                        args: Box::new([]),
                        name,
                        copy,
                    });
                    normalize(impls, types, assoc)
                };
                match types.kind(base).clone() {
                    TyKind::Tuple(elems) => {
                        let results: Box<[Ty]> = elems.iter().map(|&e| part(types, e)).collect();
                        return types.intern(TyKind::Tuple(results));
                    }
                    TyKind::Array(elem, len) => {
                        let result = part(types, elem);
                        return types.array(result, len);
                    }
                    TyKind::SizedArray(elem, len) => {
                        let result = part(types, elem);
                        return types.sized_array(result, len);
                    }
                    _ => {}
                }
            }
            // A built-in type's operator gives its `Output`.
            if let Some(output) = types.builtin_op(trait_index, base, Some(&args)) {
                return output;
            }
            let found = impls.iter().find_map(|i| {
                if i.trait_id.0 != trait_index {
                    return None;
                }
                let found = i.matches(types, base, Some(&args))?;
                let args = found.into_iter().collect::<Option<Vec<Ty>>>()?;
                let &(_, given) = i.assoc.iter().find(|(n, _)| *n == name)?;
                Some((given, i.generics.clone(), args))
            });
            match found {
                Some((given, from, to)) => {
                    let given = types.subst(given, &from, &to);
                    normalize(impls, types, given)
                }
                None => types.intern(TyKind::Assoc {
                    base,
                    trait_index,
                    args,
                    name,
                    copy,
                }),
            }
        }
        TyKind::Tuple(elems) => {
            let elems: Box<[Ty]> = elems.iter().map(|&t| normalize(impls, types, t)).collect();
            types.intern(TyKind::Tuple(elems))
        }
        TyKind::Array(elem, len) => {
            let elem = normalize(impls, types, elem);
            types.array(elem, len)
        }
        TyKind::SizedArray(elem, len) => {
            let elem = normalize(impls, types, elem);
            types.sized_array(elem, len)
        }
        TyKind::Ref { mutable, inner } => {
            let inner = normalize(impls, types, inner);
            types.reference(mutable, inner)
        }
        TyKind::Distribution(elem) => {
            let elem = normalize(impls, types, elem);
            types.intern(TyKind::Distribution(elem))
        }
        TyKind::Vec(elem) => {
            let elem = normalize(impls, types, elem);
            types.intern(TyKind::Vec(elem))
        }
        TyKind::ExternCFn { params, ret } => {
            let params: Box<[Ty]> = params.iter().map(|&t| normalize(impls, types, t)).collect();
            let ret = normalize(impls, types, ret);
            types.intern(TyKind::ExternCFn { params, ret })
        }
        TyKind::Struct(id) => {
            let def = &types.structs[id.index()];
            if def.args.is_empty() {
                return ty;
            }
            let template = def.template.unwrap_or(id);
            let old = def.args.clone();
            let args: Vec<Ty> = old.iter().map(|&t| normalize(impls, types, t)).collect();
            if args == old {
                return ty;
            }
            let id = types.instantiate(template, args);
            types.struct_ty(id)
        }
        _ => ty,
    }
}

/// Which parameter a returned reference borrows from (`spec/ownership.md` §5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BorrowRoot {
    /// `self`.
    Receiver,
    /// The `n`th parameter after `self`.
    Param(usize),
}

/// A parameter (or field path within it) that a returned reference may borrow from
/// (`spec/ownership.md` §5).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BorrowSource {
    /// Which parameter (`self` or a numbered parameter).
    pub root: BorrowRoot,
    /// Field indices within that parameter, in order; empty for the whole parameter.
    pub fields: Vec<u32>,
}

/// A function's resolved signature and where it lives.
#[derive(Clone, Debug)]
pub struct FnInfo {
    /// Its signature.
    pub sig: Sig,
    /// The struct it is a method or associated function of.
    pub owner: Option<StructId>,
    /// Its parameters as locals, in order, after `self`.
    pub params: Vec<LocalId>,
    /// `self`, for methods whose body uses it.
    pub self_local: Option<LocalId>,
    /// The receiver's type (`Self`, `ref Self` or `mut Self`), for methods.
    pub receiver_ty: Option<Ty>,
    /// Its type parameters: for a method, its struct's first, then its own; for a trait's
    /// function, `Self` first; for an `impl`'s, the `impl`'s first. Empty if it is not
    /// generic.
    pub generics: Vec<Ty>,
    /// `Self` in a trait's or an `impl`'s function.
    pub self_ty: Option<Ty>,
    /// Where a returned reference (or struct holding one) may borrow from, when fixed by
    /// explicit `[…]` annotations or by library/trait elision; `None` when inferred from the
    /// function's body by the ownership checker.
    pub return_borrows: Option<Vec<BorrowSource>>,
    /// Custom adjoint function (`adj = inv_fn`) on `unsafe rev fn` (`spec/ownership.md` §11).
    pub adj_fn: Option<FnId>,
    /// Custom single-control function (`ctrl = ctrl_fn`) on `unsafe rev fn` (`spec/ownership.md` §11).
    pub ctrl_fn: Option<FnId>,
    /// Enclosing type parameters constrained with `: Copy` by this method's `where` clause/block.
    pub extra_copy: Vec<Ty>,
}

/// How a closure captures an outer local variable (`spec/types.md` §6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    /// Copied by value into the closure environment (copyable, read-only).
    Copy,
    /// Borrowed by shared reference (`ref T`) in the closure environment.
    Ref,
    /// Borrowed by exclusive reference (`mut T`) in the closure environment.
    Mut,
    /// Moved by value into the closure environment (`mv |…|` or consumed in body).
    Move,
}

/// One captured outer variable of a closure.
#[derive(Clone, Copy, Debug)]
pub struct Capture {
    /// The outer local variable being captured.
    pub outer: LocalId,
    /// The synthetic inner local inside the closure body.
    pub inner: LocalId,
    /// How it is captured.
    pub mode: CaptureMode,
    /// The original type of the outer variable (before wrapping in `ref`/`mut` for the env struct).
    pub ty: Ty,
    /// The field type stored in the closure's environment struct.
    pub field_ty: Ty,
    /// Where the variable was first referenced in the closure.
    pub span: Span,
}

/// Type and capture metadata for a closure expression (`ExprKind::Closure`).
#[derive(Clone, Debug)]
pub struct ClosureInfo {
    /// Synthetic struct holding the captured environment.
    pub struct_id: StructId,
    /// Highest function trait this closure implements (`Fn`, `FnMut`, or `FnOnce`).
    pub kind: crate::ty::FnKind,
    /// Captured outer locals (in order of fields in `struct_id`).
    pub captures: Vec<Capture>,
    /// Closure parameter locals.
    pub params: Vec<LocalId>,
    /// Closure parameter types.
    pub param_tys: Vec<Ty>,
    /// Closure return type.
    pub ret: Ty,
    /// Whether the closure was written with `mv |…|`.
    pub is_move: bool,
    /// The closure body expression.
    pub body: ExprId,
    /// The enclosing function whose generic parameters are in scope.
    pub owner_fn: FnId,
}

/// Everything the type checker learned about a program.
#[derive(Debug, Default)]
pub struct Typed {
    /// Every type.
    pub types: Types,
    /// Each expression's type, before any [`Adjust`], indexed by [`ExprId::index`].
    pub expr_types: Vec<Ty>,
    /// What each name, path and `for` loop refers to, indexed by [`ExprId::index`].
    pub res: Vec<Res>,
    /// What each call and method call calls, indexed by [`ExprId::index`].
    pub callees: Vec<Option<Callee>>,
    /// Implicit conversions, indexed by [`ExprId::index`].
    pub adjust: Vec<Adjust>,
    /// How each method call takes its receiver, indexed by [`ExprId::index`].
    pub receivers: Vec<Option<OwnKind>>,
    /// The variable each name pattern binds, indexed by [`PatId::index`].
    pub pat_locals: Vec<Option<LocalId>>,
    /// The type of the value each pattern matches, indexed by [`PatId::index`].
    pub pat_types: Vec<Ty>,
    /// The variant each variant pattern names, indexed by [`PatId::index`].
    pub pat_variants: Vec<Option<u32>>,
    /// Every local variable.
    pub locals: Vec<Local>,
    /// Every function, indexed by [`FnId::index`].
    pub fns: Vec<FnInfo>,
    /// Module-level `const` items, by their [`ItemId`].
    pub consts: FxHashMap<ItemId, ConstInfo>,
    /// Each `sample` expression's run.
    pub runs: FxHashMap<ExprId, Run>,
    /// The program's `fn main`, in the root module of the package being compiled.
    pub main: Option<FnId>,
    /// The module each function is in, methods included, indexed by [`FnId::index`].
    pub fn_modules: Vec<ModuleId>,
    /// The type arguments of each call of a generic function or method, in the order of
    /// [`FnInfo::generics`], by the call's expression. They can mention the calling
    /// function's own type parameters.
    pub type_args: FxHashMap<ExprId, Vec<Ty>>,
    /// For `a += b` on a type of the program's own, which calls `AddAssign::add_assign` with
    /// `a` as receiver: the right side, by the place. The call is recorded on the place, in
    /// [`Typed::callees`] and the other tables by expression.
    pub assign_values: FxHashMap<ExprId, ExprId>,
    /// Every trait.
    pub traits: Vec<TraitInfo>,
    /// Every `impl`.
    pub impls: Vec<ImplInfo>,
    /// The trait each trait function belongs to.
    pub fn_traits: FxHashMap<FnId, TraitId>,
    /// The `impl` each `impl` function belongs to, by its index in [`Typed::impls`].
    pub fn_impls: FxHashMap<FnId, usize>,
    /// The name of each trait and `impl` function, to match one with the other.
    impl_names: FxHashMap<FnId, Symbol>,
    /// The type parameters whose bounds are inferred from their function's body, which
    /// writes none and is not visible to other packages (`spec/types.md` §6), with that
    /// function.
    pub inferable: FxHashMap<Ty, FnId>,
    /// Closure expressions, by their [`ExprId`].
    pub closures: FxHashMap<ExprId, ClosureInfo>,
    /// Maps each closure's synthetic environment [`StructId`] back to its closure [`ExprId`].
    pub closure_by_struct: FxHashMap<StructId, ExprId>,
    /// Types given to a parameter declared `Copy` that are copyable only if inferable
    /// parameters in them are: checked with the other inferred `Copy` bounds, by the
    /// ownership checker.
    pub copy_needs: Vec<CopyNeed>,
}

/// A type that must be copyable for a call to be allowed: what a parameter `T: Copy` is
/// given, in terms of the calling function's inferable parameters.
#[derive(Clone, Debug)]
pub struct CopyNeed {
    /// The type given.
    pub ty: Ty,
    /// The call.
    pub span: Span,
    /// The function called, and its parameter, as shown in messages.
    pub callee: String,
    /// The parameter, as shown in messages.
    pub param: String,
}

/// The block of a `sample` expression, which is run separately from the code around it.
#[derive(Clone, Copy, Debug)]
pub struct Run {
    /// The first local declared inside the run: locals before it belong to the code around
    /// it, and are copied into each run.
    pub first_local: u32,
    /// The block's type, before returned qubits are measured.
    pub ty: Ty,
}

/// The arguments of a call, after its receiver: a list from the syntax tree, or an
/// operator's right side.
#[derive(Clone, Copy, Debug)]
pub enum Args<'a> {
    /// A call's or method call's arguments.
    List(&'a [ExprId]),
    /// The right side of a binary operator.
    One([ExprId; 1]),
    /// A unary operator has none.
    None,
}

impl std::ops::Deref for Args<'_> {
    type Target = [ExprId];

    fn deref(&self) -> &[ExprId] {
        match self {
            Args::List(list) => list,
            Args::One(one) => one,
            Args::None => &[],
        }
    }
}

impl Typed {
    /// A call's receiver and arguments, if `id` is a call: a call, a method call, or an
    /// operator on a type of the program's own, which calls its `std::ops` trait's function
    /// with the left side (or the only one) as receiver (`spec/types.md` §6).
    pub fn call_parts<'a>(&self, ast: &'a Ast, id: ExprId) -> Option<(Option<ExprId>, Args<'a>)> {
        match ast.expr(id).kind {
            ExprKind::Call { args, .. } => Some((None, Args::List(ast.list(args)))),
            ExprKind::MethodCall { receiver, args, .. } => {
                Some((Some(receiver), Args::List(ast.list(args))))
            }
            ExprKind::Binary { lhs, rhs, .. } if self.callees[id.index()].is_some() => {
                Some((Some(lhs), Args::One([rhs])))
            }
            ExprKind::Unary { operand, .. } if self.callees[id.index()].is_some() => {
                Some((Some(operand), Args::None))
            }
            _ => {
                let &value = self.assign_values.get(&id)?;
                Some((Some(id), Args::One([value])))
            }
        }
    }

    /// Whether `id` is an operator that calls a `std::ops` trait's function.
    pub fn is_operator_call(&self, ast: &Ast, id: ExprId) -> bool {
        matches!(
            ast.expr(id).kind,
            ExprKind::Binary { .. } | ExprKind::Unary { .. }
        ) && self.callees[id.index()].is_some()
    }

    /// The type of `expr`.
    pub fn ty(&self, expr: ExprId) -> Ty {
        self.expr_types[expr.index()]
    }

    /// A local variable.
    pub fn local(&self, id: LocalId) -> &Local {
        &self.locals[id.index()]
    }

    /// The `impl` of `trait_id` with the arguments `trait_args` for `ty`, all without
    /// parameters in `types` (this table's, or one made from it), and the `impl`'s type
    /// arguments, if there is one.
    pub fn impl_for(
        &self,
        types: &Types,
        trait_id: TraitId,
        trait_args: &[Ty],
        ty: Ty,
    ) -> Option<(usize, Vec<Ty>)> {
        self.impls.iter().enumerate().find_map(|(index, i)| {
            if i.trait_id != trait_id {
                return None;
            }
            let found = i.matches(types, ty, Some(trait_args))?;
            let args = found.into_iter().collect::<Option<Vec<Ty>>>()?;
            Some((index, args))
        })
    }

    /// What a call of the trait function `f` runs, given its type arguments (`Self`'s
    /// first, with no parameters left, in `types`): the `impl`'s function, or the trait's
    /// default, and that function's type arguments. `None` if `f` is not a trait's function,
    /// or there is no `impl` for `Self`.
    pub fn dispatch(&self, types: &Types, f: FnId, args: &[Ty]) -> Option<(FnId, Vec<Ty>)> {
        let &trait_id = self.fn_traits.get(&f)?;
        let (&self_ty, rest) = args.split_first()?;
        let n = self.traits[trait_id.index()].params.len();
        let (trait_args, rest) = rest.split_at_checked(n)?;
        let (index, impl_args) = self.impl_for(types, trait_id, trait_args, self_ty)?;
        let provided = self.impls[index]
            .fns
            .iter()
            .copied()
            .find(|&g| self.same_fn(g, f));
        match provided {
            Some(g) => {
                let mut all = impl_args;
                all.extend_from_slice(rest);
                Some((g, all))
            }
            None => Some((f, args.to_vec())),
        }
    }

    /// Whether the `impl` function `g` provides the trait function `f`.
    fn same_fn(&self, g: FnId, f: FnId) -> bool {
        self.impl_names.get(&g) == self.impl_names.get(&f)
    }
}

/// A function a name refers to.
#[derive(Clone, Copy, Debug)]
enum FnRef {
    /// One of the program's.
    Fn(FnId),
    /// A built-in standard-library function, by its name there.
    Std(&'static str),
}

/// What the surrounding code wants from an expression.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Expect {
    /// Nothing in particular.
    None,
    /// A value of this type (coerced if possible, reported if not).
    Ty(Ty),
    /// A hint for integer literals only: `0` and `1` become `Bit` next to a `Bit`.
    Hint(Ty),
    /// The value is thrown away, as in a statement or a block of type `()`.
    Discard,
}

impl Expect {
    fn ty(self) -> Option<Ty> {
        match self {
            Expect::Ty(ty) | Expect::Hint(ty) => Some(ty),
            Expect::None | Expect::Discard => None,
        }
    }
}

/// Resolves names and checks types in `ast`.
pub fn check(ast: &Ast) -> (Typed, Vec<Diagnostic>) {
    let exprs = ast.all_exprs().len();
    let (mut scopes, diagnostics) = resolve::resolve(ast);
    let mut checker = Checker {
        ast,
        words: PathWords::new(ast),
        module: ModuleId::from_index(0),
        t: Typed {
            fn_modules: scopes.take_fn_modules(),
            expr_types: vec![Ty::ERROR; exprs],
            res: vec![Res::None; exprs],
            callees: vec![None; exprs],
            adjust: vec![Adjust::None; exprs],
            receivers: vec![None; exprs],
            pat_locals: vec![None; ast.all_pats().len()],
            pat_types: vec![Ty::ERROR; ast.all_pats().len()],
            pat_variants: vec![None; ast.all_pats().len()],
            ..Typed::default()
        },
        scopes,
        diagnostics,
        item_structs: vec![None; ast.all_items().len()],
        std_types: FxHashMap::default(),
        field_vis: FxHashMap::default(),
        methods: FxHashMap::default(),
        scope: Vec::new(),
        self_ty: None,
        ret: Ty::UNIT,
        loop_stack: Vec::new(),
        runs: 0,
        in_with: 0,
        in_adj: 0,
        lent_bindings: None,
        negating: false,
        std_enums: FxHashMap::default(),
        aliases: FxHashMap::default(),
        alias_types: FxHashMap::default(),
        resolving_aliases: Vec::new(),
        resolving_consts: Vec::new(),
        type_params: Vec::new(),
        struct_params: FxHashMap::default(),
        inference: Vec::new(),
        item_traits: FxHashMap::default(),
        param_bounds: FxHashMap::default(),
        inferred: FxHashMap::default(),
        library: false,
        operator: None,
        param_assoc: FxHashMap::default(),
        impl_assoc: Vec::new(),
        return_borrows: None,
        pending_borrows: Vec::new(),
        allow_impl_trait: false,
        impl_trait_counter: 0,
        current_fn: None,
        closure_stack: Vec::new(),
        fn_constraints: FxHashMap::default(),
        active_extra_copy: Vec::new(),
    };
    checker.collect();
    checker.check_bodies();
    checker.check_inferred_bounds();
    (checker.t, checker.diagnostics)
}

#[derive(Clone, Copy)]
struct LoopCtx {
    can_value: bool,
    expect: Expect,
    ty: Option<Ty>,
}

/// Per-function constraints from `where` clauses and `where` blocks (equality constraints
/// like `R == C` / `T == Qubit` and bounds on enclosing struct/enum parameters).
#[derive(Clone, Debug, Default)]
struct FnConstraints {
    /// Enclosing type parameters additionally constrained to `: Copy` inside this function.
    extra_copy: Vec<Ty>,
    /// Enclosing type parameters with extra trait bounds: `(param, trait_id, args, fixed_assoc)`.
    extra_bounds: Vec<(Ty, TraitId, Vec<Ty>, Vec<(Symbol, Ty)>)>,
    /// Equality constraints `lhs == rhs` verified at every call site.
    eqs: Vec<(Ty, Ty, Span)>,
    /// Normalized equality substitution `(eq_from -> eq_to)` applied inside this function's
    /// signature and body.
    eq_from: Vec<Ty>,
    eq_to: Vec<Ty>,
}

struct Checker<'a> {
    ast: &'a Ast,
    t: Typed,
    /// What each name means in each module.
    scopes: Scopes<'a>,
    /// `pkg`, `super` and `self`, which can start a path.
    words: PathWords,
    /// The module of the code being checked.
    module: ModuleId,
    diagnostics: Vec<Diagnostic>,
    /// The struct or enum each struct or enum item declares, by [`ItemId::index`].
    item_structs: Vec<Option<StructId>>,
    /// The standard library's types in the prelude: `Basis` and `State`.
    std_types: FxHashMap<Symbol, StructId>,
    /// Where each field of each struct can be used from, in declaration order.
    field_vis: FxHashMap<StructId, Vec<Visible>>,
    methods: FxHashMap<(StructId, Symbol), FnId>,
    /// Locals in scope, innermost last.
    scope: Vec<(Symbol, LocalId)>,
    /// `Self` inside a struct's methods.
    self_ty: Option<Ty>,
    /// The current function's return type.
    ret: Ty,
    /// Enclosing loops (`while`/`for` cannot break with a value; `loop` can).
    loop_stack: Vec<LoopCtx>,
    /// How many `sample` runs enclose the current code.
    runs: u32,
    /// How many `with`/`do` blocks enclose the current code.
    in_with: u32,
    in_adj: u32,
    /// While binding a `match` arm's pattern on a lent value: whether the lend is `mut`.
    lent_bindings: Option<bool>,
    /// While checking the operand of `-`: a literal there may reach a signed type's minimum.
    negating: bool,
    /// The generic definitions of `Option` and `Result`, by name, once made.
    std_enums: FxHashMap<Symbol, StructId>,
    /// Type aliases: the type each names, and where its name is.
    aliases: FxHashMap<ItemId, (TypeId, Span)>,
    /// The aliases resolved so far.
    alias_types: FxHashMap<ItemId, Ty>,
    /// The aliases being resolved, innermost last, to catch one that names itself.
    resolving_aliases: Vec<ItemId>,
    /// The `const` items currently being evaluated at compile time, to catch cycles.
    resolving_consts: Vec<ItemId>,
    /// The type parameters in scope, by name.
    type_params: Vec<(Symbol, Ty)>,
    /// The type parameters of each generic struct or enum, by name.
    struct_params: FxHashMap<StructId, Vec<(Symbol, Ty)>>,
    /// The generic calls whose type arguments are being inferred, innermost last.
    inference: Vec<Inference>,
    /// The trait each trait item declares.
    item_traits: FxHashMap<ItemId, TraitId>,
    /// The traits each type parameter is bound by.
    param_bounds: FxHashMap<Ty, Vec<(TraitId, Vec<Ty>)>>,
    /// Per-function `where` equality constraints and bounds on enclosing parameters.
    fn_constraints: FxHashMap<FnId, FnConstraints>,
    /// Enclosing type parameters treated as `Copy` while checking the current method body.
    active_extra_copy: Vec<Ty>,
    /// The trait bounds inferred for each inferable parameter so far, each with where it is
    /// needed.
    inferred: FxHashMap<Ty, Vec<(TraitId, Span)>>,
    /// Whether the package being compiled is a library: it has no `fn main`.
    library: bool,
    /// While an operator's call is checked, how it is written and where it is, so a bound
    /// it does not meet is reported as the operator's (and one of a call in its operands is
    /// not).
    operator: Option<(&'static str, Span)>,
    /// The associated types bounds fix, as `T: Measure<Result = Bit>`, by parameter, trait,
    /// trait arguments and name.
    param_assoc: FxHashMap<(Ty, TraitId, Vec<Ty>, Symbol), Ty>,
    /// While an `impl` is collected, what it says its associated types are, so its
    /// signatures can name them through `Self`.
    impl_assoc: Vec<ImplAssoc>,
    /// While resolving a function's return type, borrow annotations collected from it.
    return_borrows: Option<Vec<RawBorrow>>,
    /// Raw return-type borrow annotations collected per function, resolved once every struct's
    /// fields and generic instances are filled.
    pending_borrows: Vec<(FnId, Vec<RawBorrow>)>,
    /// Whether `impl Trait` is allowed in the type currently being resolved (function params).
    allow_impl_trait: bool,
    /// Counter for synthetic `impl Trait` type parameter names.
    impl_trait_counter: u32,
    /// Function whose body is currently being checked.
    current_fn: Option<FnId>,
    /// Active enclosing closures for variable capture tracking.
    closure_stack: Vec<ClosureCtx>,
}

/// Capture state while checking a closure body.
struct ClosureCtx {
    /// Index in `Checker::scope` where this closure's own locals begin.
    scope_mark: usize,
    /// Outer locals captured so far: `(outer, inner, ty, span)`.
    captures: Vec<(LocalId, LocalId, Ty, Span)>,
    /// True when the closure has neither an explicit `-> Ret` nor an expected return type.
    unannotated_ret: bool,
    /// Inferred return type from `return expr` statements inside an unannotated closure.
    inferred_ret: Option<Ty>,
}

/// A raw borrow annotation collected while resolving a function's return type.
type RawBorrow = (Ty, List<BorrowPlace>, Span);

/// An `impl`'s type, trait, trait arguments and associated types, while `impl`s are
/// collected.
type ImplAssoc = (Ty, TraitId, Vec<Ty>, Vec<(Symbol, Ty)>);

/// Declared generic parameters before their bounds and defaults are resolved.
type DeclaredParams = (
    Vec<(Symbol, Ty)>,
    Vec<(Ty, Vec<List<Bound>>)>,
    Vec<(Option<TypeId>, Span)>,
);

/// The type parameters of a generic call or literal, and what each is found to be so far.
struct Inference {
    params: Vec<Ty>,
    found: Vec<Option<Ty>>,
}

// Collecting items.
impl<'a> Checker<'a> {
    fn error(&mut self, span: Span, message: impl Into<String>) -> &mut Diagnostic {
        self.diagnostics.push(Diagnostic::error(span, message));
        self.diagnostics.last_mut().expect("just pushed")
    }

    fn name(&self, symbol: Symbol) -> &str {
        self.ast.name(symbol)
    }

    fn show(&self, ty: Ty) -> String {
        format!("`{}`", self.t.types.display(ty, self.ast))
    }

    fn collect(&mut self) {
        let ast = self.ast;
        let items = ast.list(ast.root);

        // The standard library's types first: `enum Basis { X, Y, Z }`. A program's own type
        // of the same name takes the name; `measure_in` still uses this one.
        let std_name = |text: &str| ast.symbols.get(text).expect("interned by the parser");
        let variant = |text: &str| VariantDef {
            name: std_name(text),
            span: Span::default(),
            data: Vec::new(),
            names: Vec::new(),
            named: false,
        };
        let basis = StructId(self.t.types.structs.len() as u32);
        self.t.types.structs.push(StructDef {
            name: std_name("Basis"),
            span: Span::default(),
            fields: Vec::new(),
            variants: Some(vec![variant("X"), variant("Y"), variant("Z")]),
            args: Vec::new(),
            bare: false,
            template: None,
            is_extern_c: false,
        });
        self.std_types.insert(std_name("Basis"), basis);
        let basis_ty = self.t.types.struct_ty(basis);
        self.t.types.basis = Some(basis_ty);
        // `enum State { Zero, One, Plus, Minus, PlusI, MinusI }`, in `state::Label`'s order.
        let state = StructId(self.t.types.structs.len() as u32);
        let labels = ["Zero", "One", "Plus", "Minus", "PlusI", "MinusI"];
        self.t.types.structs.push(StructDef {
            name: std_name("State"),
            span: Span::default(),
            fields: Vec::new(),
            variants: Some(labels.iter().map(|l| variant(l)).collect()),
            args: Vec::new(),
            bare: false,
            template: None,
            is_extern_c: false,
        });
        self.std_types.insert(std_name("State"), state);
        let state_ty = self.t.types.struct_ty(state);
        self.t.types.state = Some(state_ty);
        let std_types = self.t.types.structs.len() as u32;

        // Traits first, so any bound can name one.
        for &item in items {
            let ItemKind::Trait {
                name, fns, types, ..
            } = ast.item(item).kind
            else {
                continue;
            };
            let id = TraitId(self.t.traits.len() as u32);
            // `Self` in the trait's functions: a type parameter bound by the trait. The
            // trait's own parameters are made once struct names are known.
            let self_name = ast.symbols.get("Self").unwrap_or(name);
            let self_param = self.t.types.param(self_name, false);
            self.param_bounds.insert(self_param, vec![(id, Vec::new())]);
            self.item_traits.insert(item, id);
            self.module = self.scopes.item_module(item);
            let assoc = ast
                .list(types)
                .iter()
                .map(|a| {
                    let copy = ast
                        .list(a.bounds)
                        .iter()
                        .any(|b| matches!(ast.list(b.path), [n] if ast.name(*n) == "Copy"));
                    if ast.list(a.bounds).len() > usize::from(copy) {
                        self.error(
                            ast.item(item).span,
                            "bounds on associated types other than `Copy` are not supported yet",
                        );
                    }
                    (a.name, copy)
                })
                .collect();
            self.t.traits.push(TraitInfo {
                name,
                item,
                self_param,
                params: Vec::new(),
                defaults: Vec::new(),
                fns: ast.list(fns).to_vec(),
                assoc,
            });
            if Some(ast.module(self.module).package) == ast.std_package()
                && ast.name(name) == "Measure"
            {
                self.t.types.measure = Some(id.0);
            }
            if Some(ast.module(self.module).package) == ast.std_package()
                && let Some(op) = OPS.iter().position(|o| o.name == ast.name(name))
            {
                self.t.types.ops[op] = Some(id.0);
            }
            if Some(ast.module(self.module).package) == ast.std_package()
                && ast.name(name) == "From"
            {
                self.t.types.from_trait = Some(id.0);
            }
            if Some(ast.module(self.module).package) == ast.std_package() {
                match ast.name(name) {
                    "FnOnce" => {
                        self.t.types.fn_traits[crate::ty::FnKind::FnOnce as usize] = Some(id.0)
                    }
                    "FnMut" => {
                        self.t.types.fn_traits[crate::ty::FnKind::FnMut as usize] = Some(id.0)
                    }
                    "Fn" => self.t.types.fn_traits[crate::ty::FnKind::Fn as usize] = Some(id.0),
                    "Iterator" => self.t.types.iter_trait = Some(id.0),
                    _ => {}
                }
            }
            for &f in ast.list(fns) {
                self.t.fn_traits.insert(f, id);
                self.t.impl_names.insert(f, ast.function(f).name);
            }
        }

        // Struct, enum and alias names next, so field and parameter types can refer to any
        // of them. Bounds on struct and enum parameters wait until traits' parameters and
        // defaults exist.
        let mut struct_bounds = Vec::new();
        for &item in items {
            if let ItemKind::Type {
                name,
                name_span,
                ty,
            } = ast.item(item).kind
            {
                let text = self.name(name).to_string();
                if prelude::builtin_type(&text).is_some() {
                    let message =
                        format!("`{text}` is a built-in type; an alias needs a name of its own");
                    self.error(name_span, message);
                } else {
                    self.aliases.insert(item, (ty, name_span));
                }
                continue;
            }
            let (name, name_span, is_enum, generics, is_extern_c) = match ast.item(item).kind {
                ItemKind::Struct {
                    name,
                    name_span,
                    generics,
                    is_extern_c,
                    ..
                } => (name, name_span, false, generics, is_extern_c),
                ItemKind::Enum {
                    name,
                    name_span,
                    generics,
                    ..
                } => (name, name_span, true, generics, false),
                _ => continue,
            };
            let id = StructId(self.t.types.structs.len() as u32);
            self.item_structs[item.index()] = Some(id);
            // A generic struct or enum is a template: its arguments are its parameters.
            let module = self.scopes.item_module(item);
            self.module = module;
            let (params, typed, _) = self.declare_generic_params(generics, false);
            self.t.types.structs.push(StructDef {
                name,
                span: name_span,
                fields: Vec::new(),
                variants: is_enum.then(Vec::new),
                args: params.iter().map(|&(_, t)| t).collect(),
                bare: false,
                template: None,
                is_extern_c,
            });
            if !params.is_empty() {
                self.struct_params.insert(id, params.clone());
            }
            if !generics.params.is_empty() || !generics.wheres.is_empty() {
                struct_bounds.push((module, generics, params, typed));
            }
        }

        // Every alias, so a broken one is reported even if nothing uses it.
        let mut aliases: Vec<ItemId> = self.aliases.keys().copied().collect();
        aliases.sort_by_key(|a| self.aliases[a].1.start);
        for alias in aliases {
            self.alias_type(alias);
        }

        // Each trait's own parameters and defaults (`Self: Oracle<N>`, `Add<Rhs = Self>`):
        // parameters first, then defaults (which may name `Self` and earlier parameters), then
        // bounds on those parameters.
        let mut trait_pending = Vec::new();
        for &item in items {
            let ItemKind::Trait { generics, .. } = ast.item(item).kind else {
                continue;
            };
            if generics.params.is_empty() && generics.wheres.is_empty() {
                continue;
            }
            let id = self.item_traits[&item];
            let module = self.scopes.item_module(item);
            self.module = module;
            let (params, typed, raw_defaults) = self.declare_generic_params(generics, true);
            let param_tys: Vec<Ty> = params.iter().map(|&(_, t)| t).collect();
            let self_param = self.t.traits[id.index()].self_param;
            self.param_bounds
                .insert(self_param, vec![(id, param_tys.clone())]);
            self.t.traits[id.index()].params = param_tys;
            trait_pending.push((id, module, generics, params, typed, raw_defaults));
        }
        for &(id, module, _, ref params, _, ref raw_defaults) in &trait_pending {
            self.module = module;
            let self_param = self.t.traits[id.index()].self_param;
            self.self_ty = Some(self_param);
            self.type_params.clear();
            let mut defaults = Vec::with_capacity(params.len());
            let mut seen_default = false;
            for (&(name, param_ty), &(def, span)) in params.iter().zip(raw_defaults) {
                if let Some(def_ty) = def {
                    seen_default = true;
                    let resolved = self.resolve_type_arg(def_ty);
                    let ok = self.check_arg_kinds(&[param_ty], &[resolved], span);
                    defaults.push(Some(if ok { resolved } else { Ty::ERROR }));
                } else {
                    if seen_default {
                        self.error(
                            span,
                            "a parameter without a default cannot follow one with a default",
                        );
                    }
                    defaults.push(None);
                }
                self.type_params.push((name, param_ty));
            }
            self.type_params.clear();
            self.self_ty = None;
            self.t.traits[id.index()].defaults = defaults;
        }
        for (_, module, generics, params, typed, _) in trait_pending {
            self.module = module;
            self.resolve_generic_bounds(generics, &params, typed, false);
        }
        for (module, generics, params, typed) in struct_bounds {
            self.module = module;
            self.resolve_generic_bounds(generics, &params, typed, false);
        }

        self.t.fns = ast
            .all_fns()
            .iter()
            .map(|_| FnInfo {
                sig: Sig {
                    receiver: None,
                    params: Vec::new(),
                    ret: Ty::UNIT,
                    is_unsafe: false,
                    reversible: Reversible::Infer,
                },
                owner: None,
                params: Vec::new(),
                self_local: None,
                receiver_ty: None,
                generics: Vec::new(),
                self_ty: None,
                return_borrows: None,
                adj_fn: None,
                ctrl_fn: None,
                extra_copy: Vec::new(),
            })
            .collect();

        let mut next_struct = std_types;
        let main_root = ast.packages().first().map(|p| p.root);
        self.library = !items.iter().any(|&item| {
            matches!(ast.item(item).kind, ItemKind::Fn(f)
                if ast.name(ast.function(f).name) == "main"
                    && Some(self.scopes.item_module(item)) == main_root)
        });
        for &item_id in items {
            let item = ast.item(item_id);
            self.module = self.scopes.item_module(item_id);
            match item.kind {
                ItemKind::Fn(f) => {
                    let decl = ast.function(f);
                    self.collect_fn(f, None, Vec::new(), None);
                    if self.name(decl.name) == "main" && Some(self.module) == main_root {
                        self.t.main = Some(f);
                        self.check_main(f);
                    }
                }
                ItemKind::ExternBlock(fns) => {
                    for &f in ast.list(fns) {
                        self.collect_fn(f, None, Vec::new(), None);
                    }
                }
                ItemKind::Struct {
                    fields, methods, ..
                } => {
                    let id = StructId(next_struct);
                    next_struct += 1;
                    let self_ty = self.t.types.struct_ty(id);
                    self.self_ty = Some(self_ty);
                    self.type_params = self.struct_params.get(&id).cloned().unwrap_or_default();
                    let mut resolved: Vec<(Symbol, Ty)> = Vec::new();
                    let mut visible = Vec::new();
                    for field in ast.list(fields) {
                        if resolved.iter().any(|(name, _)| *name == field.name) {
                            let message =
                                format!("the field `{}` is declared twice", self.name(field.name));
                            self.error(field.span, message);
                        }
                        let ty = self.resolve_type(field.ty);
                        resolved.push((field.name, ty));
                        visible.push(self.visibility(field.vis));
                    }
                    self.t.types.structs[id.index()].fields = resolved;
                    self.field_vis.insert(id, visible);
                    for &method in ast.list(methods) {
                        self.visibility(ast.function(method).vis);
                        let name = ast.function(method).name;
                        if self.methods.insert((id, name), method).is_some() {
                            let message = format!("`{}` is defined twice", self.name(name));
                            let span = ast.function(method).name_span;
                            self.error(span, message);
                        }
                        self.collect_fn(method, Some(id), Vec::new(), None);
                    }
                    self.self_ty = None;
                }
                ItemKind::Enum {
                    variants, methods, ..
                } => {
                    let id = StructId(next_struct);
                    next_struct += 1;
                    let self_ty = self.t.types.struct_ty(id);
                    self.self_ty = Some(self_ty);
                    self.type_params = self.struct_params.get(&id).cloned().unwrap_or_default();
                    let mut resolved: Vec<VariantDef> = Vec::new();
                    for variant in ast.list(variants) {
                        if resolved.iter().any(|v| v.name == variant.name) {
                            let message = format!(
                                "the variant `{}` is declared twice",
                                self.name(variant.name)
                            );
                            self.error(variant.span, message);
                            continue;
                        }
                        let (data, names, named) = match variant.data {
                            VariantData::Unit => (Vec::new(), Vec::new(), false),
                            VariantData::Tuple(types) => {
                                let data = ast
                                    .list(types)
                                    .iter()
                                    .map(|&t| self.resolve_type(t))
                                    .collect();
                                (data, Vec::new(), false)
                            }
                            VariantData::Fields(fields) => {
                                let fields = ast.list(fields);
                                let data = fields.iter().map(|f| self.resolve_type(f.ty)).collect();
                                (data, fields.iter().map(|f| f.name).collect(), true)
                            }
                        };
                        resolved.push(VariantDef {
                            name: variant.name,
                            span: variant.span,
                            data,
                            names,
                            named,
                        });
                    }
                    if resolved.is_empty() {
                        self.error(item.span, "an enum needs at least one variant");
                    }
                    self.t.types.structs[id.index()].variants = Some(resolved);
                    for &method in ast.list(methods) {
                        self.visibility(ast.function(method).vis);
                        let name = ast.function(method).name;
                        let clash = self.methods.insert((id, name), method).is_some()
                            || self.t.types.structs[id.index()]
                                .variants
                                .iter()
                                .flatten()
                                .any(|v| v.name == name);
                        if clash {
                            let message = format!("`{}` is defined twice", self.name(name));
                            let span = ast.function(method).name_span;
                            self.error(span, message);
                        }
                        self.collect_fn(method, Some(id), Vec::new(), None);
                    }
                    self.self_ty = None;
                }
                ItemKind::Trait { fns, .. } => {
                    let id = self.item_traits[&item_id];
                    let info = &self.t.traits[id.index()];
                    let prefix: Vec<(Symbol, Ty)> = std::iter::once(info.self_param)
                        .chain(info.params.iter().copied())
                        .map(|t| (self.t.types.param_name(t), t))
                        .collect();
                    let self_param = info.self_param;
                    for &f in ast.list(fns) {
                        self.collect_fn(f, None, prefix.clone(), Some(self_param));
                    }
                }
                ItemKind::Impl {
                    generics,
                    bound,
                    ty,
                    fns,
                    types,
                } => {
                    let params = self.generic_params(generics);
                    self.type_params = params.clone();
                    let self_ty = self.resolve_type(ty);
                    let trait_ref = self.bound_trait(&bound, self_ty);
                    let trait_id = trait_ref.as_ref().map(|(t, _)| *t);
                    self.type_params.clear();
                    self.type_params = params.clone();
                    let assoc: Vec<(Symbol, Ty)> = ast
                        .list(types)
                        .iter()
                        .map(|a| (a.name, self.resolve_type(a.ty)))
                        .collect();
                    self.type_params.clear();
                    if let Some((trait_id, args)) = &trait_ref {
                        // Signatures can name the associated types, through `Self`.
                        self.impl_assoc
                            .push((self_ty, *trait_id, args.clone(), assoc.clone()));
                    }
                    for &f in ast.list(fns) {
                        self.collect_fn(f, None, params.clone(), Some(self_ty));
                        self.t.impl_names.insert(f, ast.function(f).name);
                    }
                    if let Some(trait_id) = trait_id {
                        let index = self.t.impls.len();
                        for &f in ast.list(fns) {
                            self.t.fn_impls.insert(f, index);
                        }
                        self.t.impls.push(ImplInfo {
                            trait_id,
                            trait_args: trait_ref.map(|(_, a)| a).unwrap_or_default(),
                            self_ty,
                            generics: params.iter().map(|&(_, t)| t).collect(),
                            fns: ast.list(fns).to_vec(),
                            assoc,
                            span: item.span,
                        });
                    }
                    // Finished `impl`s are found through `self.t.impls`.
                    self.impl_assoc.clear();
                }
                ItemKind::Use(_)
                | ItemKind::Type { .. }
                | ItemKind::Const { .. }
                | ItemKind::Error => {}
            }
            self.type_params.clear();
        }
        // Resolve module-level `const` item types and compile-time integer values.
        for &item in items {
            let ItemKind::Const {
                name_span,
                ty,
                value,
                ..
            } = ast.item(item).kind
            else {
                continue;
            };
            let module = self.scopes.item_module(item);
            self.module = module;
            let resolved_ty = self.resolve_type(ty);
            if !self.t.types.is_wildcard(resolved_ty)
                && self.t.types.linearity(resolved_ty) != crate::ty::Kind::Copyable
            {
                self.error(
                    ast.ty(ty).span,
                    "a `const` item must have a classical copyable type",
                );
            }
            if !self.t.types.is_wildcard(resolved_ty) && self.t.types.has_ref(resolved_ty) {
                self.error(
                    ast.ty(ty).span,
                    "a `const` item cannot contain a reference type",
                );
            }
            let int_val = if resolved_ty == Ty::INT {
                self.eval_const_int(item)
            } else {
                None
            };
            self.t.consts.insert(
                item,
                ConstInfo {
                    ty: resolved_ty,
                    value,
                    int_val,
                    module,
                    name_span,
                },
            );
        }
        // Instances made while fields were being resolved may have missed some.
        self.t.types.refill_instances();
        self.impl_assoc.clear();
        self.resolve_all_fn_borrows();
        self.resolve_rev_clauses();
        self.check_extern_fns();
        for index in 0..self.t.impls.len() {
            self.check_impl(index);
        }
    }

    /// The trait `bound` names, with its arguments (the `4` of `Oracle<4>`, and any omitted
    /// trailing arguments filled from the trait's defaults for `self_ty`), reporting one that
    /// is not a trait or is given the wrong number of arguments.
    fn bound_trait(&mut self, bound: &Bound, self_ty: Ty) -> Option<(TraitId, Vec<Ty>)> {
        let span = bound.span;
        let (at, rest) = self.qualify(bound.path, span)?;
        let [name] = *rest else {
            let message = format!("cannot find the trait `{}`", self.path_text(bound.path));
            self.error(span, message);
            return None;
        };
        let found = match at {
            None => self
                .scopes
                .lexical(self.module, name, Ns::Type)
                .or_else(|| self.prelude_trait(name)),
            Some(module) => self.scopes.qualified(self.module, module, name, Ns::Type),
        };
        let trait_id = match self.found(found, name, span) {
            Some(Binding::Item(item)) => self.item_traits.get(&item).copied(),
            _ => None,
        };
        let Some(trait_id) = trait_id else {
            let message = format!("cannot find the trait `{}`", self.path_text(bound.path));
            self.error(span, message);
            return None;
        };
        let ast = self.ast;
        let given: Vec<TypeId> = ast
            .list(bound.args)
            .iter()
            .filter_map(|a| match *a {
                BoundArg::Type(t) => Some(t),
                BoundArg::Assoc { .. } => None,
            })
            .collect();
        let params = self.t.traits[trait_id.index()].params.clone();
        let defaults = self.t.traits[trait_id.index()].defaults.clone();
        let self_param = self.t.traits[trait_id.index()].self_param;
        let max = params.len();
        let min = defaults.iter().take_while(|d| d.is_none()).count();
        if given.len() < min || given.len() > max {
            let trait_name = self.name(self.t.traits[trait_id.index()].name).to_string();
            let takes = if min == max {
                format!("{max} argument{}", if max == 1 { "" } else { "s" })
            } else if min == 0 {
                format!("at most {max} argument{}", if max == 1 { "" } else { "s" })
            } else {
                format!("{min} to {max} arguments")
            };
            let message = format!(
                "`{trait_name}` takes {takes}, but {} {} given",
                given.len(),
                if given.len() == 1 { "is" } else { "are" }
            );
            self.error(span, message);
            return None;
        }
        let mut args: Vec<Ty> = given
            .into_iter()
            .map(|t| self.resolve_type_arg(t))
            .collect();
        for i in args.len()..max {
            let Some(def) = defaults.get(i).copied().flatten() else {
                break;
            };
            let mut from = Vec::with_capacity(1 + i);
            let mut to = Vec::with_capacity(1 + i);
            from.push(self_param);
            to.push(self_ty);
            from.extend_from_slice(&params[..i]);
            to.extend_from_slice(&args[..i]);
            args.push(self.t.types.subst(def, &from, &to));
        }
        if params.len() == args.len() && !self.check_arg_kinds(&params, &args, span) {
            return None;
        }
        Some((trait_id, args))
    }

    /// The associated types `bound` fixes, as `Measure<Result = Bit>`, reporting names the
    /// trait does not have.
    fn bound_assoc(&mut self, bound: &Bound, trait_id: TraitId) -> Vec<(Symbol, Ty)> {
        let mut fixed = Vec::new();
        for arg in self.ast.list(bound.args) {
            let BoundArg::Assoc { name, ty } = *arg else {
                continue;
            };
            let known = self.t.traits[trait_id.index()]
                .assoc
                .iter()
                .any(|(n, _)| *n == name);
            if !known {
                let trait_name = self.name(self.t.traits[trait_id.index()].name).to_string();
                let message = format!(
                    "`{}` is not an associated type of `{trait_name}`",
                    self.name(name)
                );
                self.error(bound.span, message);
                continue;
            }
            let ty = self.resolve_type(ty);
            fixed.push((name, ty));
        }
        fixed
    }

    /// Checks an `impl` against its trait: every function the trait has no default for is
    /// there, with the trait's signature for `Self`; it is in the trait's package or the
    /// type's; and no other `impl` gives the same trait for the same type.
    fn check_impl(&mut self, index: usize) {
        let ast = self.ast;
        let info = self.t.impls[index].clone();
        let trait_info = self.t.traits[info.trait_id.index()].clone();
        let trait_name = self.name(trait_info.name).to_string();
        let shown = self.show(info.self_ty);
        for &g in &info.fns {
            let name = ast.function(g).name;
            let Some(&f) = trait_info
                .fns
                .iter()
                .find(|&&f| ast.function(f).name == name)
            else {
                let message = format!("`{}` is not a function of `{trait_name}`", self.name(name));
                self.error(ast.function(g).name_span, message);
                continue;
            };
            self.check_impl_fn(f, g, &info, &trait_name);
        }
        for &(name, copy) in &trait_info.assoc {
            match info.assoc.iter().find(|(n, _)| *n == name) {
                None => {
                    let message = format!(
                        "this `impl` of `{trait_name}` for {shown} lacks `type {}`",
                        self.name(name)
                    );
                    self.error(info.span, message);
                }
                Some(&(_, ty)) if copy && self.t.types.linearity(ty) != Kind::Copyable => {
                    let message = format!(
                        "`{trait_name}` needs `{}` to be `Copy`, but {} is not",
                        self.name(name),
                        self.show(ty)
                    );
                    self.error(info.span, message);
                }
                Some(_) => {}
            }
        }
        for &(name, _) in &info.assoc {
            if !trait_info.assoc.iter().any(|(n, _)| *n == name) {
                let message = format!(
                    "`{}` is not an associated type of `{trait_name}`",
                    self.name(name)
                );
                self.error(info.span, message);
            }
        }
        for &f in &trait_info.fns {
            let decl = ast.function(f);
            let provided = info.fns.iter().any(|&g| ast.function(g).name == decl.name);
            if !provided && decl.body.is_none() {
                let message = format!(
                    "this `impl` of `{trait_name}` for {shown} lacks `{}`",
                    self.name(decl.name)
                );
                self.error(info.span, message);
            }
        }
        // Coherence: the `impl` is in the package of the trait, of the type, or of a local
        // type argument of a generic trait (e.g. `impl From<Local> for Float`).
        let impl_module = self.scopes.item_module(
            ast.list(ast.root)
                .iter()
                .copied()
                .find(|&i| ast.item(i).span == info.span)
                .expect("the impl's item"),
        );
        let package = ast.module(impl_module).package;
        let trait_package = ast.module(self.scopes.item_module(trait_info.item)).package;
        let pkg_of = |ty: Ty| {
            self.struct_of(ty).and_then(|s| {
                let template = self.t.types.structs[s.index()].template.unwrap_or(s);
                let item = self
                    .item_structs
                    .iter()
                    .position(|&id| id == Some(template))?;
                Some(
                    ast.module(self.scopes.item_module(ItemId::from_index(item)))
                        .package,
                )
            })
        };
        let type_package = pkg_of(info.self_ty);
        let local_trait_arg = info
            .trait_args
            .iter()
            .any(|&arg| pkg_of(self.t.types.deref(arg)) == Some(package));
        if package != trait_package && type_package != Some(package) && !local_trait_arg {
            let message = format!(
                "an `impl` of `{trait_name}` for {shown} must be in the package of `{trait_name}` or of the type"
            );
            self.error(info.span, message).help =
                Some("so two packages can never give the same one".into());
        }
        // No two `impl`s of the trait, with the same arguments, for the same type.
        for earlier in 0..index {
            let other = &self.t.impls[earlier];
            if other.trait_id != info.trait_id {
                continue;
            }
            let mut params = info.generics.clone();
            params.extend(&other.generics);
            let types = &self.t.types;
            let one_way = |a: &ImplInfo, b: &ImplInfo| {
                let mut found = vec![None; params.len()];
                types.match_params(a.self_ty, b.self_ty, &params, &mut found)
                    && a.trait_args.len() == b.trait_args.len()
                    && a.trait_args
                        .iter()
                        .zip(&b.trait_args)
                        .all(|(&p, &t)| types.match_params(p, t, &params, &mut found))
            };
            let overlap = one_way(other, &info) || one_way(&info, other);
            if overlap {
                let trait_name = self.trait_text(info.trait_id, &info.trait_args);
                let message = format!("`{trait_name}` is implemented for {shown} twice");
                let span = other.span;
                self.error(info.span, message)
                    .labels
                    .push((span, "first here".into()));
            }
        }
    }

    /// Checks that the `impl` function `g` has the signature of the trait function `f`
    /// for the `impl`'s type, and makes it reversible if `f` is declared so.
    fn check_impl_fn(&mut self, f: FnId, g: FnId, info: &ImplInfo, trait_name: &str) {
        let trait_sig = self.t.fns[f.index()].sig.clone();
        let impl_sig = self.t.fns[g.index()].sig.clone();
        let trait_generics = self.t.fns[f.index()].generics.clone();
        let impl_generics = self.t.fns[g.index()].generics.clone();
        // `Self` and the trait's arguments, then the trait function's own parameters, for
        // the `impl`'s.
        let own = &impl_generics[info.generics.len()..];
        let span = self.ast.function(g).name_span;
        let name = self.name(self.ast.function(f).name).to_string();
        let before = 1 + info.trait_args.len();
        if own.len() + before != trait_generics.len() {
            let wanted = trait_generics.len().saturating_sub(before);
            let message = format!(
                "`{name}` takes {wanted} type parameter{} in `{trait_name}`",
                if wanted == 1 { "" } else { "s" }
            );
            self.error(span, message);
            return;
        }
        let mut to = vec![info.self_ty];
        to.extend_from_slice(&info.trait_args);
        to.extend_from_slice(own);
        let impls = std::slice::from_ref(info);
        let types = &mut self.t.types;
        let want_params: Vec<Ty> = trait_sig
            .params
            .iter()
            .map(|&t| {
                let t = types.subst(t, &trait_generics, &to);
                normalize(impls, types, t)
            })
            .collect();
        let want_ret = types.subst(trait_sig.ret, &trait_generics, &to);
        let want_ret = normalize(impls, types, want_ret);
        if trait_sig.receiver != impl_sig.receiver
            || want_params != impl_sig.params
            || want_ret != impl_sig.ret
        {
            let message = format!("`{name}` has a different signature than in `{trait_name}`");
            self.error(span, message);
        }
        if trait_sig.reversible == Reversible::Yes {
            self.t.fns[g.index()].sig.reversible = Reversible::Yes;
        }
        // An `impl` function cannot borrow from sources the trait's signature does not allow.
        if let Some(allowed) = self.t.fns[f.index()].return_borrows.clone() {
            match &self.t.fns[g.index()].return_borrows {
                None => self.t.fns[g.index()].return_borrows = Some(allowed),
                Some(actual) => {
                    let ok = actual.iter().all(|s| {
                        allowed
                            .iter()
                            .any(|a| a.root == s.root && s.fields.starts_with(&a.fields))
                    });
                    if !ok {
                        let message = format!(
                            "`{name}` borrows from a parameter that `{trait_name}` does not allow"
                        );
                        self.error(span, message);
                    }
                }
            }
        }
    }

    /// Makes the type and size parameters of `generics`, written in the current module.
    fn generic_params(&mut self, generics: Generics) -> Vec<(Symbol, Ty)> {
        let (params, typed, _) = self.declare_generic_params(generics, false);
        self.resolve_generic_bounds(generics, &params, typed, false);
        params
    }

    /// Makes a function's own generic parameters and resolves trait bounds on those own
    /// parameters; enclosing-parameter bounds and `==` constraints are resolved in `collect_fn`.
    fn generic_params_fn(&mut self, generics: Generics) -> Vec<(Symbol, Ty)> {
        let (params, typed, _) = self.declare_generic_params(generics, false);
        self.resolve_generic_bounds(generics, &params, typed, true);
        params
    }

    /// Creates the type and size parameter `Ty`s for `generics`, without resolving trait
    /// bounds yet. Returns the parameters, each type parameter with its bound lists, and each
    /// parameter's raw default (if any) and span.
    fn declare_generic_params(
        &mut self,
        generics: Generics,
        allow_defaults: bool,
    ) -> DeclaredParams {
        let ast = self.ast;
        let is_copy = |bound: &Bound| {
            matches!(ast.list(bound.path), [n] if matches!(ast.name(*n), "Copy" | "Fn"))
                && (ast.name(ast.list(bound.path)[0]) == "Fn" || bound.args.is_empty())
        };
        let mut params = Vec::new();
        let mut typed = Vec::new();
        let mut defaults = Vec::new();
        for param in ast.list(generics.params) {
            if params.iter().any(|&(n, _)| n == param.name) {
                let message = format!(
                    "the parameter `{}` is declared twice",
                    self.name(param.name)
                );
                self.error(param.span, message);
                continue;
            }
            match param.kind {
                GenericKind::Size { ty, default } => {
                    if default.is_some() && !allow_defaults {
                        self.error(param.span, "defaults are only allowed on trait parameters");
                    }
                    if self.resolve_type(ty) != Ty::INT {
                        let span = ast.ty(ty).span;
                        self.error(span, "a size parameter is an `Int`: `const N: Int`");
                    }
                    for pred in ast.list(generics.wheres) {
                        if pred.name == param.name
                            && matches!(pred.kind, WherePredKind::Bounds(_))
                        {
                            let message = format!(
                                "`{}` is a size, which takes no bounds",
                                self.name(pred.name)
                            );
                            self.error(pred.span, message);
                        }
                    }
                    params.push((param.name, self.t.types.size_param(param.name)));
                    defaults.push((default, param.span));
                }
                GenericKind::Type { bounds, default } => {
                    if default.is_some() && !allow_defaults {
                        self.error(param.span, "defaults are only allowed on trait parameters");
                    }
                    let mut lists = vec![bounds];
                    lists.extend(ast.list(generics.wheres).iter().filter_map(|pred| {
                        match pred.kind {
                            WherePredKind::Bounds(b) if pred.name == param.name => Some(b),
                            _ => None,
                        }
                    }));
                    let copy = lists.iter().any(|&l| ast.list(l).iter().any(is_copy));
                    let ty = self.t.types.param(param.name, copy);
                    params.push((param.name, ty));
                    typed.push((ty, lists));
                    defaults.push((default, param.span));
                }
            }
        }
        (params, typed, defaults)
    }

    /// Resolves trait bounds and `where` clauses for parameters created by
    /// [`Checker::declare_generic_params`].
    fn resolve_generic_bounds(
        &mut self,
        generics: Generics,
        params: &[(Symbol, Ty)],
        typed: Vec<(Ty, Vec<List<Bound>>)>,
        allow_outer: bool,
    ) {
        let ast = self.ast;
        let is_copy = |bound: &Bound| {
            matches!(ast.list(bound.path), [n] if ast.name(*n) == "Copy") && bound.args.is_empty()
        };
        let outer = self.type_params.len();
        self.type_params.extend(params.iter().copied());
        for (ty, lists) in typed {
            let mut traits = Vec::new();
            for &list in &lists {
                for bound in ast.list(list) {
                    if is_copy(bound) {
                        continue;
                    }
                    let Some((trait_id, args)) = self.bound_trait(bound, ty) else {
                        continue;
                    };
                    // `T: Measure<Result = Bit>`: the associated types the bound fixes.
                    for (name, fixed) in self.bound_assoc(bound, trait_id) {
                        self.param_assoc
                            .insert((ty, trait_id, args.clone(), name), fixed);
                    }
                    traits.push((trait_id, args));
                }
            }
            if !traits.is_empty() {
                self.param_bounds.insert(ty, traits);
            }
        }
        self.type_params.truncate(outer);
        if !allow_outer {
            for pred in ast.list(generics.wheres) {
                if !ast
                    .list(generics.params)
                    .iter()
                    .any(|p| p.name == pred.name)
                {
                    let message =
                        format!("`{}` is not a type parameter here", self.name(pred.name));
                    self.error(pred.span, message);
                } else if matches!(pred.kind, WherePredKind::Eq(_)) {
                    self.error(
                        pred.span,
                        "equality constraints (`==`) are supported on functions, methods, and `where` blocks inside structs/enums",
                    );
                }
            }
        }
    }

    /// A trait of the prelude named `name`: one in the standard library's root module, such
    /// as `Measure`.
    fn prelude_trait(&self, name: Symbol) -> Option<Found> {
        let std = self.ast.std_package()?;
        let root = self.ast.package(std).root;
        self.scopes.qualified(self.module, root, name, Ns::Type)
    }

    /// The trait `name` names in the module `at`, or here, without reporting anything.
    fn trait_at(&self, at: Option<ModuleId>, name: Symbol) -> Option<TraitId> {
        let found = match at {
            None => self
                .scopes
                .lexical(self.module, name, Ns::Type)
                .or_else(|| self.prelude_trait(name)),
            Some(module) => self.scopes.qualified(self.module, module, name, Ns::Type),
        }?;
        match found {
            Found::Entry(Entry {
                binding: Binding::Item(item),
                ..
            }) => self.item_traits.get(&item).copied(),
            _ => None,
        }
    }

    /// Resolves associated types in `ty` that are known: through an `impl`, a bound that
    /// fixes one (`T: Measure<Result = Bit>`), or an `impl` being collected.
    fn resolve_assoc(&mut self, ty: Ty) -> Ty {
        let ty = normalize(&self.t.impls, &mut self.t.types, ty);
        let TyKind::Assoc {
            base,
            trait_index,
            ref args,
            name,
            ..
        } = *self.t.types.kind(ty)
        else {
            return ty;
        };
        let key = (base, TraitId(trait_index), args.to_vec(), name);
        if let Some(&fixed) = self.param_assoc.get(&key) {
            return fixed;
        }
        // `Fn` / `FnMut` / `FnOnce` associated `Output`: closures resolve directly, and a
        // stronger bound (`Fn`) satisfies weaker ones (`FnMut`, `FnOnce`).
        if let Some(needed) = self.t.types.fn_trait_kind(trait_index)
            && self.name(name) == "Output"
        {
            if let Some(s) = self.struct_of(base) {
                let template = self.t.types.structs[s.index()].template.unwrap_or(s);
                if let Some(&cid) = self.t.closure_by_struct.get(&template) {
                    let info = &self.t.closures[&cid];
                    let ret = info.ret;
                    let from = self.t.types.structs[template.index()].args.clone();
                    let to = self.t.types.structs[s.index()].args.clone();
                    if !from.is_empty() && from != to {
                        return self.t.types.subst(ret, &from, &to);
                    }
                    return ret;
                }
            }
            for k in [
                crate::ty::FnKind::Fn,
                crate::ty::FnKind::FnMut,
                crate::ty::FnKind::FnOnce,
            ] {
                if k >= needed
                    && let Some(tid) = self.t.types.fn_traits[k as usize]
                    && let Some(&fixed) =
                        self.param_assoc
                            .get(&(base, TraitId(tid), key.2.clone(), name))
                {
                    return fixed;
                }
            }
        }
        // The latest first: in an `impl`'s own signatures, `Self::Output` is its own.
        let found = self
            .impl_assoc
            .iter()
            .rev()
            .find_map(|(self_ty, t, a, assoc)| {
                (*self_ty == base && t.0 == trait_index && *a == key.2)
                    .then(|| assoc.iter().find(|(n, _)| *n == name).map(|&(_, t)| t))
                    .flatten()
            });
        found.unwrap_or(ty)
    }

    /// The associated type `name` of `base`, through the traits it implements. For a generic
    /// trait, the arguments are those of `base`'s bound, of the `impl` being collected, or of
    /// `base`'s only `impl`s of it.
    fn assoc_type(&mut self, base: Ty, name: Symbol, span: Span) -> Ty {
        let found = (0..self.t.traits.len())
            .map(|t| TraitId(t as u32))
            .filter(|&t| self.implements(base, t, None))
            .find_map(|t| {
                let &(_, copy) = self.t.traits[t.index()]
                    .assoc
                    .iter()
                    .find(|(n, _)| *n == name)?;
                Some((t, copy))
            });
        let Some((trait_id, copy)) = found else {
            let message = format!(
                "{} has no associated type `{}`",
                self.show(base),
                self.name(name)
            );
            self.error(span, message);
            return Ty::ERROR;
        };
        let args = match self.assoc_args(base, trait_id) {
            Ok(args) => args,
            Err(()) => {
                let message = format!(
                    "{} implements `{}` with several arguments, so `{}::{}` could be several types",
                    self.show(base),
                    self.name(self.t.traits[trait_id.index()].name),
                    self.show(base).trim_matches('`'),
                    self.name(name)
                );
                self.error(span, message).help =
                    Some("name it through a bound that gives the arguments".into());
                return Ty::ERROR;
            }
        };
        let ty = self.t.types.intern(TyKind::Assoc {
            base,
            trait_index: trait_id.0,
            args: args.into(),
            name,
            copy,
        });
        self.resolve_assoc(ty)
    }

    /// The arguments of `trait_id` that `base` implements it with, when that is one list: an
    /// error when there are several.
    fn assoc_args(&mut self, base: Ty, trait_id: TraitId) -> Result<Vec<Ty>, ()> {
        if self.t.traits[trait_id.index()].params.is_empty() {
            return Ok(Vec::new());
        }
        if let Some((_, _, args, _)) = self
            .impl_assoc
            .iter()
            .rev()
            .find(|(t, id, ..)| *t == base && *id == trait_id)
        {
            return Ok(args.clone());
        }
        let mut lists: Vec<Vec<Ty>> = self
            .param_bounds
            .get(&base)
            .into_iter()
            .flatten()
            .filter(|(t, _)| *t == trait_id)
            .map(|(_, args)| args.clone())
            .collect();
        for index in 0..self.t.impls.len() {
            let i = &self.t.impls[index];
            if i.trait_id != trait_id {
                continue;
            }
            let Some(found) = i.matches(&self.t.types, base, None) else {
                continue;
            };
            let Some(to) = found.into_iter().collect::<Option<Vec<Ty>>>() else {
                continue;
            };
            let (from, pattern) = (i.generics.clone(), i.trait_args.clone());
            let args: Vec<Ty> = pattern
                .iter()
                .map(|&a| self.t.types.subst(a, &from, &to))
                .collect();
            if !lists.contains(&args) {
                lists.push(args);
            }
        }
        lists.dedup();
        match lists.len() {
            1 => Ok(lists.pop().expect("one")),
            _ => Err(()),
        }
    }

    /// Whether `ty` implements `trait_id`, with the arguments `args` if given (any if not):
    /// a type parameter bound by it, or a type with an `impl` of it.
    fn implements(&self, ty: Ty, trait_id: TraitId, args: Option<&[Ty]>) -> bool {
        let types = &self.t.types;
        if types.is_wildcard(ty) {
            return true;
        }
        if types.as_param(ty).is_some() {
            let inferred = args.is_none_or(<[Ty]>::is_empty)
                && self
                    .inferred
                    .get(&ty)
                    .is_some_and(|b| b.iter().any(|&(t, _)| t == trait_id));
            let needed_fn = types.fn_trait_kind(trait_id.0);
            return inferred
                || self.param_bounds.get(&ty).is_some_and(|bounds| {
                    bounds.iter().any(|(t, given)| {
                        let trait_matches = *t == trait_id
                            || needed_fn.is_some_and(|nk| {
                                types.fn_trait_kind(t.0).is_some_and(|bk| bk >= nk)
                            });
                        trait_matches
                            && args.is_none_or(|args| {
                                args.len() == given.len()
                                    && args
                                        .iter()
                                        .zip(given)
                                        .all(|(&a, &g)| a == g || types.is_wildcard(a))
                            })
                    })
                });
        }
        // Closures implement `FnOnce` (always), `FnMut` (if >= FnMut), and `Fn` (if == Fn).
        if let Some(needed) = types.fn_trait_kind(trait_id.0)
            && let TyKind::Struct(s) = *types.kind(ty)
        {
            let template = types.structs[s.index()].template.unwrap_or(s);
            if let Some(&cid) = self.t.closure_by_struct.get(&template) {
                let info = &self.t.closures[&cid];
                if info.kind < needed {
                    return false;
                }
                let Some(args) = args else {
                    return true;
                };
                let [want_args] = *args else {
                    return false;
                };
                if types.is_wildcard(want_args) {
                    return true;
                }
                let want_elems: &[Ty] = match types.kind(want_args) {
                    TyKind::Unit => &[],
                    TyKind::Tuple(elems) => elems,
                    _ => return false,
                };
                if want_elems.len() != info.param_tys.len() {
                    return false;
                }
                // Check concrete params (accounting for generic struct substitution).
                let from = &types.structs[template.index()].args;
                let to = &types.structs[s.index()].args;
                return want_elems.iter().zip(&info.param_tys).all(|(&w, &p)| {
                    if types.is_wildcard(w) || types.is_wildcard(p) {
                        return true;
                    }
                    let actual = if let Some(pos) = from.iter().position(|&f| f == p) {
                        to.get(pos).copied().unwrap_or(p)
                    } else {
                        p
                    };
                    w == actual
                });
            }
        }
        // Built-in types implement `std::ops` by their built-in operators, and
        // `std::convert::From` by their built-in lossless conversions.
        if types.builtin_op(trait_id.0, ty, args).is_some()
            || types.builtin_from(trait_id.0, ty, args)
        {
            return true;
        }
        if Some(trait_id.0) == types.measure {
            if types.is_measurable(ty) {
                return true;
            }
            // Tuples and arrays measure element by element.
            match types.kind(ty) {
                TyKind::Tuple(elems) => {
                    return !elems.is_empty()
                        && elems.iter().all(|&e| self.implements(e, trait_id, args));
                }
                &TyKind::Array(elem, _) | &TyKind::SizedArray(elem, _) => {
                    return self.implements(elem, trait_id, args);
                }
                _ => {}
            }
        }
        // An `impl` for a generic type matches instances whose arguments are parameters too.
        self.t
            .impls
            .iter()
            .any(|i| i.trait_id == trait_id && i.matches(types, ty, args).is_some())
    }

    /// The arguments with which `ty` implements `trait_id`, when there is exactly one list
    /// of them: from its bounds, or its `impl`s. `None` if there are none or several, or an
    /// `impl` leaves one open.
    fn only_trait_args(&mut self, ty: Ty, trait_id: TraitId) -> Option<Vec<Ty>> {
        let mut lists: Vec<Vec<Ty>> = Vec::new();
        if self.t.types.as_param(ty).is_some() {
            for (t, args) in self.param_bounds.get(&ty).into_iter().flatten() {
                if *t == trait_id && !lists.contains(args) {
                    lists.push(args.clone());
                }
            }
        } else {
            for i in 0..self.t.impls.len() {
                let info = &self.t.impls[i];
                if info.trait_id != trait_id {
                    continue;
                }
                let Some(found) = info.matches(&self.t.types, ty, None) else {
                    continue;
                };
                let found: Vec<Ty> = found.into_iter().collect::<Option<_>>()?;
                let (from, args) = (info.generics.clone(), info.trait_args.clone());
                let args: Vec<Ty> = args
                    .iter()
                    .map(|&a| self.t.types.subst(a, &from, &found))
                    .collect();
                if !lists.contains(&args) {
                    lists.push(args);
                }
            }
        }
        match <[Vec<Ty>; 1]>::try_from(lists) {
            Ok([only]) => Some(only),
            Err(_) => None,
        }
    }

    /// The type the alias `item` names, if it is one (`spec/types.md` §2).
    fn alias_type(&mut self, item: ItemId) -> Option<Ty> {
        if let Some(&ty) = self.alias_types.get(&item) {
            return Some(ty);
        }
        let &(id, span) = self.aliases.get(&item)?;
        if self.resolving_aliases.contains(&item) {
            let ItemKind::Type { name, .. } = self.ast.item(item).kind else {
                unreachable!("an alias")
            };
            let message = format!("the alias `{}` names itself", self.name(name));
            self.error(span, message).help = Some(
                "an alias names another type; for a type that holds itself, use an enum".into(),
            );
            self.alias_types.insert(item, Ty::ERROR);
            return Some(Ty::ERROR);
        }
        // The alias's type is written in its own module.
        let module = std::mem::replace(&mut self.module, self.scopes.item_module(item));
        self.resolving_aliases.push(item);
        let ty = self.resolve_type(id);
        self.resolving_aliases.pop();
        self.module = module;
        // A cycle through this alias was reported where it closed.
        let ty = *self.alias_types.entry(item).or_insert(ty);
        Some(ty)
    }

    /// The type parameters in scope in `f`'s body, by name.
    fn fn_type_params(&self, f: FnId) -> Vec<(Symbol, Ty)> {
        let generics = &self.t.fns[f.index()].generics;
        generics
            .iter()
            .map(|&t| {
                let p = self.t.types.as_param(t).expect("a type parameter");
                (self.t.types.params[p.index()].name, t)
            })
            .collect()
    }

    /// `main` takes no parameters and returns `()` (`spec/execution.md` §6).
    fn check_main(&mut self, f: FnId) {
        let decl = *self.ast.function(f);
        let sig = &self.t.fns[f.index()].sig;
        if !sig.params.is_empty() || sig.ret != Ty::UNIT {
            self.error(
                decl.name_span,
                "`main` must take no parameters and return `()`",
            )
            .help = Some("print results instead of returning them".into());
        }
    }

    /// Resolves `where` equality constraints (`P == RHS`) and bounds targeting enclosing
    /// struct/enum parameters for a function or method.
    fn resolve_fn_where_constraints(
        &mut self,
        wheres: List<WherePred>,
        own_names: &[Symbol],
    ) -> FnConstraints {
        let mut out = FnConstraints::default();
        let preds: Vec<WherePred> = self.ast.list(wheres).to_vec();
        if preds.is_empty() {
            return out;
        }
        let is_copy = |ast: &Ast, bound: &Bound| {
            matches!(ast.list(bound.path), [n] if matches!(ast.name(*n), "Copy" | "Fn"))
                && (ast.name(ast.list(bound.path)[0]) == "Fn" || bound.args.is_empty())
        };
        let is_exact_copy = |ast: &Ast, bound: &Bound| {
            matches!(ast.list(bound.path), [n] if ast.name(*n) == "Copy") && bound.args.is_empty()
        };

        for pred in preds {
            let found_param = self
                .type_params
                .iter()
                .rev()
                .find(|&&(n, _)| n == pred.name)
                .map(|&(_, t)| t);
            let Some(param_ty) = found_param else {
                let kind_word = match pred.kind {
                    WherePredKind::Bounds(_) => "type",
                    WherePredKind::Eq(_) => "generic",
                };
                let message = format!(
                    "`{}` is not a {kind_word} parameter here",
                    self.name(pred.name)
                );
                self.error(pred.span, message);
                continue;
            };
            match pred.kind {
                WherePredKind::Bounds(bounds) => {
                    // Own parameters' bounds were already resolved by `resolve_generic_bounds`.
                    if own_names.contains(&pred.name) {
                        continue;
                    }
                    if self.t.types.is_size(param_ty) {
                        let message = format!(
                            "`{}` is a size, which takes no bounds",
                            self.name(pred.name)
                        );
                        self.error(pred.span, message);
                        continue;
                    }
                    let bound_list: Vec<Bound> = self.ast.list(bounds).to_vec();
                    for bound in &bound_list {
                        if is_copy(self.ast, bound) && !out.extra_copy.contains(&param_ty) {
                            out.extra_copy.push(param_ty);
                        }
                        if is_exact_copy(self.ast, bound) {
                            continue;
                        }
                        let Some((trait_id, args)) = self.bound_trait(bound, param_ty) else {
                            continue;
                        };
                        let fixed = self.bound_assoc(bound, trait_id);
                        out.extra_bounds.push((param_ty, trait_id, args, fixed));
                    }
                }
                WherePredKind::Eq(rhs_id) => {
                    let rhs_ty = self.resolve_type_arg(rhs_id);
                    if rhs_ty == Ty::ERROR {
                        continue;
                    }
                    let lhs_is_size = self.t.types.is_size(param_ty);
                    let rhs_is_size = self.t.types.is_size(rhs_ty);
                    if lhs_is_size != rhs_is_size {
                        let name = self.name(pred.name).to_string();
                        let message = if lhs_is_size {
                            format!(
                                "`{name}` is a size parameter, so it cannot equal type {}",
                                self.show(rhs_ty)
                            )
                        } else {
                            format!(
                                "`{name}` is a type parameter, so it cannot equal size {}",
                                self.show(rhs_ty)
                            )
                        };
                        self.error(pred.span, message);
                        continue;
                    }
                    out.eqs.push((param_ty, rhs_ty, pred.span));
                }
            }
        }

        // Normalize `eqs` into an acyclic substitution `(eq_from -> eq_to)`.
        for &(lhs, rhs, span) in &out.eqs {
            let lhs_cur = self.t.types.subst(lhs, &out.eq_from, &out.eq_to);
            let rhs_cur = self.t.types.subst(rhs, &out.eq_from, &out.eq_to);
            if lhs_cur == rhs_cur || lhs_cur == Ty::ERROR || rhs_cur == Ty::ERROR {
                continue;
            }
            let bind = if self.t.types.as_param(lhs_cur).is_some()
                && !self.ty_mentions_param(rhs_cur, lhs_cur)
            {
                Some((lhs_cur, rhs_cur))
            } else if self.t.types.as_param(rhs_cur).is_some()
                && !self.ty_mentions_param(lhs_cur, rhs_cur)
            {
                Some((rhs_cur, lhs_cur))
            } else {
                None
            };
            if let Some((from, to)) = bind {
                for existing in &mut out.eq_to {
                    *existing = self.t.types.subst(*existing, &[from], &[to]);
                }
                out.eq_from.push(from);
                out.eq_to.push(to);
            } else {
                let message = format!(
                    "unsatisfiable equality constraint: {} cannot equal {}",
                    self.show(lhs_cur),
                    self.show(rhs_cur)
                );
                self.error(span, message);
            }
        }
        out
    }

    /// Whether `ty` mentions type/size parameter `param`.
    fn ty_mentions_param(&self, ty: Ty, param: Ty) -> bool {
        if ty == param {
            return true;
        }
        match self.t.types.kind(ty) {
            TyKind::Tuple(elems) => elems.iter().any(|&t| self.ty_mentions_param(t, param)),
            TyKind::Array(elem, _)
            | TyKind::Distribution(elem)
            | TyKind::Vec(elem)
            | TyKind::Ref { inner: elem, .. } => self.ty_mentions_param(*elem, param),
            TyKind::SizedArray(elem, len) => {
                self.ty_mentions_param(*elem, param) || self.ty_mentions_param(*len, param)
            }
            TyKind::SizeSum { terms, .. } => {
                terms.iter().any(|&(p, _)| self.ty_mentions_param(p, param))
            }
            TyKind::SizeOp { lhs, rhs, .. } => {
                self.ty_mentions_param(*lhs, param) || self.ty_mentions_param(*rhs, param)
            }
            TyKind::Struct(id) => self.t.types.structs[id.index()]
                .args
                .iter()
                .any(|&a| self.ty_mentions_param(a, param)),
            TyKind::Assoc { base, args, .. } => {
                self.ty_mentions_param(*base, param)
                    || args.iter().any(|&a| self.ty_mentions_param(a, param))
            }
            TyKind::ExternCFn { params, ret } => {
                params.iter().any(|&p| self.ty_mentions_param(p, param))
                    || self.ty_mentions_param(*ret, param)
            }
            _ => false,
        }
    }

    /// Resolves `f`'s signature. A method of `owner` sees its struct's type parameters; a
    /// trait's or an `impl`'s function sees `prefix` first, and `Self` is `self_ty`.
    fn collect_fn(
        &mut self,
        f: FnId,
        owner: Option<StructId>,
        prefix: Vec<(Symbol, Ty)>,
        self_ty: Option<Ty>,
    ) {
        let decl = *self.ast.function(f);
        let outer = std::mem::take(&mut self.type_params);
        let outer_self = self.self_ty;
        if self_ty.is_some() {
            self.self_ty = self_ty;
        }
        let mut scope = owner
            .and_then(|o| self.struct_params.get(&o).cloned())
            .unwrap_or_default();
        scope.extend(prefix);
        self.type_params = scope;
        let own = self.generic_params_fn(decl.generics);
        // A function's own type parameters with no bounds written have them inferred, unless
        // the function is a trait's or an `impl`'s, or other packages can call it.
        let package = self.ast.module(self.module).package;
        let exported = decl.vis == Vis::Pub && (package.index() != 0 || self.library);
        if self_ty.is_none() && !exported {
            let ast = self.ast;
            for &(name, ty) in &own {
                let written = ast.list(decl.generics.params).iter().any(|p| {
                    p.name == name
                        && matches!(p.kind, GenericKind::Type { bounds, .. } if !bounds.is_empty())
                }) || ast
                    .list(decl.generics.wheres)
                    .iter()
                    .any(|w| w.name == name);
                if !self.t.types.is_size(ty) && !written {
                    self.t.inferable.insert(ty, f);
                }
            }
        }
        let own_names: Vec<Symbol> = own.iter().map(|&(n, _)| n).collect();
        self.type_params.extend(own);
        let base_generics_len = self.type_params.len();
        let mut generics: Vec<Ty> = self.type_params.iter().map(|&(_, t)| t).collect();

        // Resolve `where` equality constraints (`R == C`, `T == Qubit`) and trait/`Copy` bounds
        // on enclosing struct/enum parameters. Keep `sig` in terms of the original parameters so
        // call-site type inference can still infer every parameter independently; the equality
        // substitution is applied when checking the function body (`check_bodies`).
        let constraints = self.resolve_fn_where_constraints(decl.generics.wheres, &own_names);

        let prev_impl = std::mem::replace(&mut self.allow_impl_trait, true);
        let params = self
            .ast
            .list(decl.params)
            .iter()
            .map(|p| self.resolve_type(p.ty))
            .collect();
        self.allow_impl_trait = prev_impl;
        // Include any synthesized `impl Trait` type parameters appended during param resolution.
        for &(_, t) in &self.type_params[base_generics_len..] {
            generics.push(t);
        }
        self.return_borrows = Some(Vec::new());
        let ret = decl.ret.map_or(Ty::UNIT, |ty| self.resolve_type(ty));
        let raw_borrows = self.return_borrows.take().unwrap_or_default();
        self.pending_borrows.push((f, raw_borrows));
        if decl.receiver.is_some() && owner.is_none() && self_ty.is_none() {
            let span = decl.receiver.map_or(decl.name_span, |r| r.span);
            self.error(
                span,
                "`self` is only allowed in methods inside a struct or enum",
            );
        }
        self.type_params = outer;
        self.self_ty = outer_self;
        let extra_copy = constraints.extra_copy.clone();
        if !constraints.extra_copy.is_empty()
            || !constraints.extra_bounds.is_empty()
            || !constraints.eqs.is_empty()
        {
            self.fn_constraints.insert(f, constraints);
        }
        // Generic code cannot see an `impl`'s body, so a trait's function is reversible only
        // if declared so.
        let in_trait = self.t.fn_traits.contains_key(&f);
        let info = &mut self.t.fns[f.index()];
        info.owner = owner;
        info.generics = generics;
        info.self_ty = self_ty;
        info.extra_copy = extra_copy;
        info.sig = Sig {
            receiver: decl.receiver.map(|r| r.kind),
            params,
            ret,
            is_unsafe: decl.is_unsafe || decl.extern_kind == ExternKind::CImport,
            reversible: if decl.is_foreign_import() {
                Reversible::No
            } else if decl.is_rev {
                Reversible::Yes
            } else if in_trait {
                Reversible::No
            } else {
                Reversible::Infer
            },
        };
    }

    /// Checks `extern` host functions, `extern "C"` imports/exports, and `extern "C" struct`
    /// definitions (`spec/interop.md` §1–4).
    /// Resolves and type-checks `adj = inv_fn` and `ctrl = ctrl_fn` clauses on
    /// `unsafe rev fn` declarations (`spec/ownership.md` §11).
    fn resolve_rev_clauses(&mut self) {
        let ast = self.ast;
        for index in 0..ast.all_fns().len() {
            let decl = *ast.function(FnId::from_index(index));
            if decl.adj_fn.is_none() && decl.ctrl_fn.is_none() {
                continue;
            }
            self.module = self.t.fn_modules[index];
            let sig = self.t.fns[index].sig.clone();
            if let Some((adj_sym, span)) = decl.adj_fn {
                match self.path_fn(None, adj_sym, span) {
                    Ok(Some(FnRef::Fn(inv))) => {
                        let inv_sig = &self.t.fns[inv.index()].sig;
                        if inv_sig.params != sig.params || inv_sig.ret != sig.ret {
                            let name = self.name(adj_sym).to_string();
                            self.error(
                                span,
                                format!(
                                    "custom adjoint `{name}` must have the same parameter and return types as `{}`",
                                    self.name(decl.name)
                                ),
                            );
                        } else {
                            self.t.fns[index].adj_fn = Some(inv);
                        }
                    }
                    _ => {
                        let name = self.name(adj_sym).to_string();
                        self.error(
                            span,
                            format!("cannot find custom adjoint function `{name}`"),
                        );
                    }
                }
            }
            if let Some((ctrl_sym, span)) = decl.ctrl_fn {
                match self.path_fn(None, ctrl_sym, span) {
                    Ok(Some(FnRef::Fn(cfn))) => {
                        let ref_qubit = self.t.types.reference(false, Ty::QUBIT);
                        let mut expected_params = Vec::with_capacity(1 + sig.params.len());
                        expected_params.push(ref_qubit);
                        expected_params.extend_from_slice(&sig.params);
                        let cfn_sig = &self.t.fns[cfn.index()].sig;
                        if cfn_sig.params != expected_params || cfn_sig.ret != sig.ret {
                            let name = self.name(ctrl_sym).to_string();
                            self.error(
                                span,
                                format!(
                                    "custom controlled function `{name}` must take `(ref Qubit, …)` matching `{}`",
                                    self.name(decl.name)
                                ),
                            );
                        } else {
                            self.t.fns[index].ctrl_fn = Some(cfn);
                        }
                    }
                    _ => {
                        let name = self.name(ctrl_sym).to_string();
                        self.error(
                            span,
                            format!("cannot find custom controlled function `{name}`"),
                        );
                    }
                }
            }
        }
    }

    fn check_extern_fns(&mut self) {
        self.check_extern_c_structs();
        let count = self.ast.all_fns().len();
        for index in 0..count {
            let f = FnId::from_index(index);
            let decl = *self.ast.function(f);
            if decl.test != noev_syntax::ast::TestKind::None {
                if decl.is_foreign_import() || decl.extern_kind != ExternKind::None {
                    self.error(decl.name_span, "a `test fn` cannot be `extern`");
                }
                if decl.is_rev {
                    self.error(decl.name_span, "a `test fn` cannot be `rev`");
                }
                if !self.t.fns[index].generics.is_empty() {
                    self.error(decl.name_span, "a `test fn` cannot have generic parameters");
                }
                if !self.t.fns[index].sig.params.is_empty() {
                    self.error(decl.name_span, "a `test fn` cannot take parameters");
                }
                if self.t.fns[index].sig.ret != Ty::UNIT && self.t.fns[index].sig.ret != Ty::ERROR {
                    self.error(decl.name_span, "a `test fn` must return `()`");
                }
            }
            match decl.extern_kind {
                ExternKind::None => continue,
                ExternKind::Host => {
                    if decl.is_rev {
                        self.error(
                            decl.name_span,
                            "an `extern fn` cannot be `rev` (foreign calls are not reversible)",
                        );
                    }
                    if decl.is_unsafe {
                        self.error(
                            decl.name_span,
                            "a host `extern fn` is safe and does not take `unsafe`",
                        );
                    }
                    if decl.is_circuit {
                        self.error(decl.name_span, "an `extern fn` cannot be `circuit fn`");
                    }
                    if !self.t.fns[index].generics.is_empty() {
                        self.error(
                            decl.name_span,
                            "an `extern fn` cannot have generic parameters",
                        );
                        continue;
                    }
                    let params = self.t.fns[index].sig.params.clone();
                    let ret = self.t.fns[index].sig.ret;
                    let param_spans: Vec<Span> = self
                        .ast
                        .list(decl.params)
                        .iter()
                        .map(|p| self.ast.ty(p.ty).span)
                        .collect();
                    for (ty, span) in params.into_iter().zip(param_spans) {
                        self.check_extern_boundary_ty(ty, span, "parameter");
                    }
                    if let Some(ret_expr) = decl.ret {
                        let span = self.ast.ty(ret_expr).span;
                        self.check_extern_boundary_ty(ret, span, "return type");
                    }
                }
                ExternKind::CImport | ExternKind::CExport => {
                    let label = if decl.extern_kind == ExternKind::CImport {
                        "an `extern \"C\"` import"
                    } else {
                        "an `extern \"C\" fn`"
                    };
                    if decl.is_rev {
                        self.error(decl.name_span, format!("{label} cannot be `rev`"));
                    }
                    if decl.extern_kind == ExternKind::CImport && decl.is_unsafe {
                        self.error(
                            decl.name_span,
                            "an `extern \"C\"` import is implicitly unsafe and does not take `unsafe`",
                        );
                    }
                    if decl.is_circuit {
                        self.error(decl.name_span, format!("{label} cannot be `circuit fn`"));
                    }
                    if !self.t.fns[index].generics.is_empty() {
                        self.error(
                            decl.name_span,
                            format!("{label} cannot have generic parameters"),
                        );
                        continue;
                    }
                    let params = self.t.fns[index].sig.params.clone();
                    let ret = self.t.fns[index].sig.ret;
                    let param_spans: Vec<Span> = self
                        .ast
                        .list(decl.params)
                        .iter()
                        .map(|p| self.ast.ty(p.ty).span)
                        .collect();
                    for (ty, span) in params.into_iter().zip(param_spans) {
                        self.check_c_param_ty(ty, span);
                    }
                    if let Some(ret_expr) = decl.ret {
                        let span = self.ast.ty(ret_expr).span;
                        self.check_c_ret_ty(ret, span);
                    }
                }
            }
        }
    }

    fn check_extern_c_structs(&mut self) {
        let items = self.ast.list(self.ast.root).to_vec();
        for item_id in items {
            let ItemKind::Struct {
                name_span,
                fields,
                is_extern_c: true,
                ..
            } = self.ast.item(item_id).kind
            else {
                continue;
            };
            let Some(id) = self.item_structs[item_id.index()] else {
                continue;
            };
            if !self.t.types.structs[id.index()].args.is_empty() {
                self.error(
                    name_span,
                    "an `extern \"C\" struct` cannot have generic parameters",
                );
                continue;
            }
            let field_tys: Vec<Ty> = self.t.types.structs[id.index()]
                .fields
                .iter()
                .map(|&(_, t)| t)
                .collect();
            let field_spans: Vec<Span> = self
                .ast
                .list(fields)
                .iter()
                .map(|f| self.ast.ty(f.ty).span)
                .collect();
            for (ty, span) in field_tys.into_iter().zip(field_spans) {
                if !self.is_c_field_ty(ty, 0) {
                    let shown = self.show(ty);
                    self.error(
                        span,
                        format!("an `extern \"C\" struct` field cannot have type `{shown}`"),
                    );
                }
            }
        }
    }

    /// Whether `ty` is a valid C value type inside an `extern "C" struct` or array element
    /// (`spec/interop.md` §3): numbers, `Bool`, `Bit`, `extern "C" struct`, `extern "C" fn`,
    /// or arrays of these.
    fn is_c_field_ty(&self, ty: Ty, depth: usize) -> bool {
        if depth > 64 || ty == Ty::ERROR {
            return true;
        }
        match self.t.types.kind(ty) {
            TyKind::Int
            | TyKind::Float
            | TyKind::F32
            | TyKind::I8
            | TyKind::I16
            | TyKind::I32
            | TyKind::I64
            | TyKind::U8
            | TyKind::U16
            | TyKind::U32
            | TyKind::U64
            | TyKind::Bool
            | TyKind::Bit => true,
            TyKind::Array(elem, _) => self.is_c_field_ty(*elem, depth + 1),
            TyKind::Struct(id) => {
                let def = &self.t.types.structs[id.index()];
                def.is_extern_c && def.variants.is_none()
            }
            TyKind::ExternCFn { .. } => true,
            _ => false,
        }
    }

    /// Whether `ty` can be passed or returned by value across the C ABI (same as
    /// `is_c_field_ty` except arrays cannot cross by value — only by `ref`/`mut`).
    fn is_c_by_value_ty(&self, ty: Ty) -> bool {
        if ty == Ty::ERROR {
            return true;
        }
        if matches!(self.t.types.kind(ty), TyKind::Array(..)) {
            return false;
        }
        self.is_c_field_ty(ty, 0)
    }

    fn check_c_param_ty(&mut self, ty: Ty, span: Span) {
        if ty == Ty::ERROR {
            return;
        }
        if let TyKind::Ref { inner, .. } = *self.t.types.kind(ty) {
            match *self.t.types.kind(inner) {
                TyKind::Array(elem, _) if self.is_c_field_ty(elem, 0) => return,
                TyKind::Struct(id)
                    if self.t.types.structs[id.index()].is_extern_c
                        && self.t.types.structs[id.index()].variants.is_none() =>
                {
                    return;
                }
                _ => {}
            }
        } else if self.is_c_by_value_ty(ty) {
            return;
        }
        let shown = self.show(ty);
        self.error(
            span,
            format!("`{shown}` cannot be passed across an `extern \"C\"` boundary"),
        );
    }

    fn check_c_ret_ty(&mut self, ty: Ty, span: Span) {
        if ty == Ty::ERROR || ty == Ty::UNIT || self.is_c_by_value_ty(ty) {
            return;
        }
        let shown = self.show(ty);
        self.error(
            span,
            format!("`{shown}` cannot be returned across an `extern \"C\"` boundary"),
        );
    }

    fn check_extern_boundary_ty(&mut self, ty: Ty, span: Span, role: &str) {
        if ty == Ty::ERROR {
            return;
        }
        if self.t.types.has_ref(ty) {
            let shown = self.show(ty);
            self.error(
                span,
                format!("an `extern fn` {role} cannot hold a reference (found `{shown}`)"),
            );
        } else if self.t.types.linearity(ty) != Kind::Copyable {
            let shown = self.show(ty);
            self.error(
                span,
                format!("an `extern fn` {role} must be classical and copyable (found `{shown}`)"),
            );
        }
    }

    /// Resolves return-type borrow annotations (`ref[a, b] T`, `Window[r]`, `mut[self.s] T`)
    /// and applies elision for library `pub` and trait functions (`spec/ownership.md` §5).
    /// Runs after all struct fields and generic instances are filled so `has_ref` is exact.
    fn resolve_all_fn_borrows(&mut self) {
        let pending = std::mem::take(&mut self.pending_borrows);
        for (f, raw) in pending {
            let decl = self.ast.function(f);
            let fn_name = self.name(decl.name).to_string();
            let info = &self.t.fns[f.index()];
            let ret = info.sig.ret;
            let params = info.sig.params.clone();
            let self_base = info
                .self_ty
                .or_else(|| info.owner.map(|s| self.t.types.struct_ty(s)));
            let receiver_can_borrow = decl.receiver.is_some_and(|r| {
                r.kind != OwnKind::Mv || self_base.is_some_and(|t| self.t.types.has_ref(t))
            });

            if !raw.is_empty() {
                let mut resolved = Vec::new();
                for (ty, list, span) in raw {
                    if !self.t.types.is_wildcard(ty) && !self.t.types.has_ref(ty) {
                        let message = format!(
                            "{} does not hold a reference, so it cannot have a borrow annotation",
                            self.show(ty)
                        );
                        self.error(span, message);
                        continue;
                    }
                    for &place in self.ast.list(list) {
                        let root_name = self.name(place.root);
                        let (root, mut cur_ty) = if root_name == "self" {
                            if decl.receiver.is_none() {
                                self.error(
                                    place.span,
                                    format!("`self` is not a parameter of `{fn_name}`"),
                                );
                                continue;
                            }
                            if !receiver_can_borrow {
                                self.error(
                                    place.span,
                                    "`self` is taken by value and holds no reference, so the return value cannot borrow from it",
                                );
                                continue;
                            }
                            (BorrowRoot::Receiver, self_base.unwrap_or(Ty::ERROR))
                        } else if let Some(idx) = self
                            .ast
                            .list(decl.params)
                            .iter()
                            .position(|p| p.name == place.root)
                        {
                            let param_ty = params[idx];
                            if !self.t.types.is_wildcard(param_ty)
                                && !self.t.types.has_ref(param_ty)
                            {
                                let message = format!(
                                    "`{root_name}` holds no reference, so the return value cannot borrow from it"
                                );
                                self.error(place.span, message);
                                continue;
                            }
                            (BorrowRoot::Param(idx), param_ty)
                        } else {
                            let message =
                                format!("`{root_name}` is not a parameter of `{fn_name}`");
                            self.error(place.span, message);
                            continue;
                        };

                        let mut fields = Vec::new();
                        let mut ok = true;
                        for &field_sym in self.ast.list(place.fields) {
                            cur_ty = self.t.types.deref(cur_ty);
                            if let TyKind::Struct(s) = *self.t.types.kind(cur_ty)
                                && self.t.types.structs[s.index()].variants.is_none()
                                && let Some((idx, &(_, fty))) = self.t.types.structs[s.index()]
                                    .fields
                                    .iter()
                                    .enumerate()
                                    .find(|(_, (n, _))| *n == field_sym)
                            {
                                fields.push(idx as u32);
                                cur_ty = fty;
                            } else if !self.t.types.is_wildcard(cur_ty) {
                                let message = format!(
                                    "{} has no field `{}`",
                                    self.show(cur_ty),
                                    self.name(field_sym)
                                );
                                self.error(place.span, message);
                                ok = false;
                                break;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            let src = BorrowSource { root, fields };
                            if !resolved.contains(&src) {
                                resolved.push(src);
                            }
                        }
                    }
                }
                self.t.fns[f.index()].return_borrows = Some(resolved);
            } else if self.t.types.has_ref(ret) {
                let package = self.ast.module(self.t.fn_modules[f.index()]).package;
                let in_trait = self.t.fn_traits.contains_key(&f);
                let exported = decl.vis == Vis::Pub && (package.index() != 0 || self.library);
                if exported || in_trait || decl.body.is_none() {
                    let sources = if receiver_can_borrow {
                        vec![BorrowSource {
                            root: BorrowRoot::Receiver,
                            fields: Vec::new(),
                        }]
                    } else {
                        let candidates: Vec<usize> = params
                            .iter()
                            .enumerate()
                            .filter(|&(_, &t)| self.t.types.has_ref(t))
                            .map(|(i, _)| i)
                            .collect();
                        if candidates.len() == 1 {
                            vec![BorrowSource {
                                root: BorrowRoot::Param(candidates[0]),
                                fields: Vec::new(),
                            }]
                        } else if candidates.is_empty() {
                            if decl.body.is_none() {
                                let span = decl.ret.map_or(decl.name_span, |t| self.ast.ty(t).span);
                                self.error(
                                    span,
                                    format!(
                                        "`{fn_name}` returns a reference, but no parameter holds one"
                                    ),
                                );
                            }
                            Vec::new()
                        } else {
                            let span = decl.ret.map_or(decl.name_span, |t| self.ast.ty(t).span);
                            let message = format!(
                                "`{fn_name}` returns a reference, and more than one parameter could be its source"
                            );
                            self.error(span, message).help = Some(
                                "name which parameters it may borrow from, e.g. `ref[a, b] T`"
                                    .into(),
                            );
                            candidates
                                .into_iter()
                                .map(|i| BorrowSource {
                                    root: BorrowRoot::Param(i),
                                    fields: Vec::new(),
                                })
                                .collect()
                        }
                    };
                    self.t.fns[f.index()].return_borrows = Some(sources);
                }
            }
        }
    }

    /// A type argument: a type, or a size (`4`, or a size parameter `N`).
    fn resolve_type_arg(&mut self, id: TypeId) -> Ty {
        let ast = self.ast;
        match ast.ty(id).kind {
            TypeKind::Size(n) => self.t.types.intern(TyKind::Size(n)),
            TypeKind::SizeExpr(e) => self.size_expr(e).unwrap_or(Ty::ERROR),
            TypeKind::Path(segments) if let [name] = *ast.list(segments) => {
                if let Some(ty) = self.size_param(name) {
                    ty
                } else if let Some(item) = self.path_const(None, name, ast.ty(id).span)
                    && let Some(v) = self.eval_const_int(item)
                    && v >= 0
                {
                    self.t.types.intern(TyKind::Size(v as u64))
                } else {
                    self.resolve_type(id)
                }
            }
            _ => self.resolve_type(id),
        }
    }

    /// The size parameter `name` names here, if it names one.
    /// The size an array's length `id` computes: numbers and size parameters joined with
    /// `+`, and `*` with a number on one side (`spec/types.md` §6). Reports anything else.
    fn size_expr(&mut self, id: ExprId) -> Option<Ty> {
        let expr = *self.ast.expr(id);
        let size = match expr.kind {
            ExprKind::Int(n) => Some(self.t.types.intern(TyKind::Size(n))),
            ExprKind::Name(name) => {
                let found = match self.t.res[id.index()] {
                    Res::Size(size) => Some(size),
                    Res::Const(item) => self
                        .eval_const_int(item)
                        .filter(|&v| v >= 0)
                        .map(|v| self.t.types.intern(TyKind::Size(v as u64))),
                    _ => self.size_param(name).or_else(|| {
                        let item = self.path_const(None, name, expr.span)?;
                        let v = self.eval_const_int(item)?;
                        if v < 0 {
                            self.error(expr.span, "an array length cannot be negative");
                            return None;
                        }
                        self.t.res[id.index()] = Res::Const(item);
                        Some(self.t.types.intern(TyKind::Size(v as u64)))
                    }),
                };
                if found.is_none() {
                    let message = format!(
                        "cannot find the size `{0}`; declare it with `const {0}: Int`",
                        self.name(name)
                    );
                    self.error(expr.span, message);
                    return None;
                }
                found
            }
            ExprKind::Path(segments) => {
                let (at, rest) = self.qualify(segments, expr.span)?;
                let [name] = *rest else {
                    self.error(expr.span, "expected a constant integer size");
                    return None;
                };
                let Some(item) = self.path_const(at, name, expr.span) else {
                    self.error(
                        expr.span,
                        format!("cannot find the constant `{}`", self.path_text(segments)),
                    );
                    return None;
                };
                let Some(v) = self.eval_const_int(item) else {
                    self.error(
                        expr.span,
                        "this constant cannot be evaluated as an integer size",
                    );
                    return None;
                };
                if v < 0 {
                    self.error(expr.span, "an array length cannot be negative");
                    return None;
                }
                self.t.res[id.index()] = Res::Const(item);
                Some(self.t.types.intern(TyKind::Size(v as u64)))
            }
            ExprKind::Binary {
                op: BinaryOp::Add,
                lhs,
                rhs,
            } => {
                let (a, b) = (self.size_expr(lhs)?, self.size_expr(rhs)?);
                self.t.types.size_add(a, b)
            }
            ExprKind::Binary {
                op: BinaryOp::Mul,
                lhs,
                rhs,
            } => {
                let (a, b) = (self.size_expr(lhs)?, self.size_expr(rhs)?);
                self.t.types.size_mul(a, b)
            }
            ExprKind::Binary {
                op: BinaryOp::Div,
                lhs,
                rhs,
            } => {
                let (a, b) = (self.size_expr(lhs)?, self.size_expr(rhs)?);
                match self.t.types.size_div(a, b) {
                    Ok(size) => Some(size),
                    Err(msg) => {
                        self.error(expr.span, msg);
                        return None;
                    }
                }
            }
            ExprKind::Binary {
                op: BinaryOp::Sub,
                lhs,
                rhs,
            } => {
                let (a, b) = (self.size_expr(lhs)?, self.size_expr(rhs)?);
                match self.t.types.size_sub(a, b) {
                    Some(size) => Some(size),
                    None => {
                        self.error(expr.span, "this size is negative");
                        return None;
                    }
                }
            }
            _ => {
                self.error(
                    expr.span,
                    "the length of an array must be a number, a size parameter, or an arithmetic expression on them",
                )
                .help = Some("such as `4`, `N`, `N + 1`, `N - M`, `N * M` or `N / 2`".into());
                return None;
            }
        };
        if size.is_none() {
            self.error(expr.span, "this size is too large");
        }
        size
    }

    fn size_param(&self, name: Symbol) -> Option<Ty> {
        let &(_, ty) = self.type_params.iter().rev().find(|&&(n, _)| n == name)?;
        self.t.types.is_size(ty).then_some(ty)
    }

    /// Reports each argument that is a size where its parameter is a type, or the reverse.
    /// Returns whether there were none.
    fn check_arg_kinds(&mut self, params: &[Ty], args: &[Ty], span: Span) -> bool {
        let mut ok = true;
        for (&p, &arg) in params.iter().zip(args) {
            let types = &self.t.types;
            if types.is_size(p) == types.is_size(arg) || types.is_wildcard(arg) {
                continue;
            }
            let param = types.display(p, self.ast);
            let message = if types.is_size(p) {
                format!("`{param}` is a size, but {} is a type", self.show(arg))
            } else {
                format!(
                    "`{param}` is a type, but `{}` is a size",
                    types.display(arg, self.ast)
                )
            };
            self.error(span, message);
            ok = false;
        }
        ok
    }

    fn resolve_type(&mut self, id: TypeId) -> Ty {
        let ast = self.ast;
        let node = ast.ty(id);
        match node.kind {
            TypeKind::Error => Ty::ERROR,
            TypeKind::Unit => Ty::UNIT,
            TypeKind::Ref {
                mutable,
                borrows,
                inner,
            } => {
                let inner = self.resolve_type(inner);
                let ty = self.t.types.reference(mutable, inner);
                if !borrows.is_empty() {
                    if let Some(collected) = &mut self.return_borrows {
                        collected.push((ty, borrows, node.span));
                    } else {
                        self.error(
                            node.span,
                            "borrow annotations are only allowed in function return types",
                        );
                    }
                }
                ty
            }
            TypeKind::Borrowed { inner, borrows } => {
                let ty = self.resolve_type(inner);
                if !borrows.is_empty() {
                    if let Some(collected) = &mut self.return_borrows {
                        collected.push((ty, borrows, node.span));
                    } else {
                        self.error(
                            node.span,
                            "borrow annotations are only allowed in function return types",
                        );
                    }
                }
                ty
            }
            TypeKind::Tuple(elems) => {
                let elems: Box<[Ty]> = ast
                    .list(elems)
                    .iter()
                    .map(|&t| self.resolve_type(t))
                    .collect();
                self.t.types.intern(TyKind::Tuple(elems))
            }
            TypeKind::Array { elem, len } => {
                let elem = self.resolve_type(elem);
                match len {
                    Len::Int(len) => self.t.types.array(elem, len),
                    Len::Expr(len) => match self.size_expr(len) {
                        Some(len) => self.t.types.sized_array(elem, len),
                        None => Ty::ERROR,
                    },
                    Len::Param(name) => {
                        if let Some(len) = self.size_param(name) {
                            self.t.types.sized_array(elem, len)
                        } else if let Some(item) = self.path_const(None, name, node.span)
                            && let Some(v) = self.eval_const_int(item)
                        {
                            if v < 0 {
                                self.error(node.span, "an array length cannot be negative");
                                Ty::ERROR
                            } else {
                                self.t.types.array(elem, v as u64)
                            }
                        } else {
                            let message = format!(
                                "cannot find the size `{0}`; declare it with `const {0}: Int`",
                                self.name(name)
                            );
                            self.error(node.span, message);
                            Ty::ERROR
                        }
                    }
                }
            }
            TypeKind::Size(_) | TypeKind::SizeExpr(_) => {
                self.error(node.span, "a size is not a type");
                Ty::ERROR
            }
            TypeKind::ExternCFn { params, ret } => {
                let params: Vec<Ty> = ast
                    .list(params)
                    .iter()
                    .map(|&t| self.resolve_type(t))
                    .collect();
                let ret = ret.map_or(Ty::UNIT, |t| self.resolve_type(t));
                self.t.types.extern_c_fn(params, ret)
            }
            TypeKind::ImplTrait(bounds) => {
                if !self.allow_impl_trait {
                    self.error(
                        node.span,
                        "`impl Trait` is only allowed in function parameter types",
                    );
                    return Ty::ERROR;
                }
                let is_copy = ast.list(bounds).iter().any(|b| {
                    matches!(ast.list(b.path), [n] if matches!(ast.name(*n), "Copy" | "Fn"))
                        && (ast.name(ast.list(b.path)[0]) == "Fn" || b.args.is_empty())
                });
                let idx = self.impl_trait_counter;
                self.impl_trait_counter += 1;
                // Reuse the first bound's trait name (or fallback symbol) for readable diagnostics.
                let synth_name = ast
                    .list(bounds)
                    .first()
                    .and_then(|b| ast.list(b.path).last().copied())
                    .unwrap_or_else(|| ast.function(FnId::from_index(0)).name);
                let _ = idx;
                let ty = self.t.types.param(synth_name, is_copy);
                let mut resolved_bounds = Vec::new();
                for bound in ast.list(bounds) {
                    if matches!(ast.list(bound.path), [n] if ast.name(*n) == "Copy")
                        && bound.args.is_empty()
                    {
                        continue;
                    }
                    if let Some((trait_id, args)) = self.bound_trait(bound, ty) {
                        for (assoc_name, assoc_ty) in self.bound_assoc(bound, trait_id) {
                            self.param_assoc
                                .insert((ty, trait_id, args.clone(), assoc_name), assoc_ty);
                        }
                        if !resolved_bounds.contains(&(trait_id, args.clone())) {
                            resolved_bounds.push((trait_id, args));
                        }
                    }
                }
                if !resolved_bounds.is_empty() {
                    self.param_bounds.insert(ty, resolved_bounds);
                }
                self.type_params.push((synth_name, ty));
                ty
            }
            TypeKind::Generic { path, args } => {
                let args: Vec<Ty> = ast
                    .list(args)
                    .iter()
                    .map(|&a| self.resolve_type_arg(a))
                    .collect();
                let name = self.path_text(path);
                match (name.as_str(), args.as_slice()) {
                    ("Distribution", &[elem]) => {
                        if !self.t.types.is_wildcard(elem)
                            && (self.t.types.linearity(elem) != Kind::Copyable
                                || !self.t.types.is_printable(elem))
                        {
                            let message = format!(
                                "a `Distribution` holds copyable classical values, but {} is not one",
                                self.show(elem)
                            );
                            self.error(node.span, message);
                        }
                        self.t.types.intern(TyKind::Distribution(elem))
                    }
                    ("Distribution", _) => {
                        self.error(node.span, "`Distribution` takes one type argument");
                        Ty::ERROR
                    }
                    ("Vec", &[elem]) => {
                        if !self.t.types.is_wildcard(elem)
                            && self.t.types.linearity(elem) == Kind::Linear
                        {
                            let message = format!(
                                "a `Vec` holds classical values, not linear type {}",
                                self.show(elem)
                            );
                            self.error(node.span, message);
                        }
                        self.t.types.vec_ty(elem)
                    }
                    ("Vec", _) => {
                        self.error(node.span, "`Vec` takes one type argument");
                        Ty::ERROR
                    }
                    _ if let Some(template) = self.generic_struct(path, node.span) => {
                        let expected = self.t.types.structs[template.index()].args.len();
                        if args.len() != expected {
                            let message = format!(
                                "`{name}` takes {expected} type argument{}, but {} {} given",
                                if expected == 1 { "" } else { "s" },
                                args.len(),
                                if args.len() == 1 { "was" } else { "were" }
                            );
                            self.error(node.span, message);
                            return Ty::ERROR;
                        }
                        let params = self.t.types.structs[template.index()].args.clone();
                        if !self.check_arg_kinds(&params, &args, node.span) {
                            return Ty::ERROR;
                        }
                        let id = self.t.types.instantiate(template, args);
                        self.t.types.struct_ty(id)
                    }
                    ("Option", &[value]) => self.std_enum(vec![value]),
                    ("Result", &[value, error]) => self.std_enum(vec![value, error]),
                    ("Option", _) => {
                        self.error(node.span, "`Option` takes one type argument");
                        Ty::ERROR
                    }
                    ("Result", _) => {
                        self.error(node.span, "`Result` takes two type arguments")
                            .help =
                            Some("write `Result<T, E>`: the value's type, then the error's".into());
                        Ty::ERROR
                    }
                    _ => {
                        let message = format!("`{name}` takes no type arguments");
                        self.error(node.span, message);
                        Ty::ERROR
                    }
                }
            }
            TypeKind::Path(segments) => {
                let Some((at, rest)) = self.qualify(segments, node.span) else {
                    return Ty::ERROR;
                };
                if let [single] = rest {
                    let name = ast.name(*single);
                    if name == "Self" && at.is_none() && self.self_ty.is_none() {
                        self.error(node.span, "`Self` is only available inside a struct");
                        return Ty::ERROR;
                    }
                    if let Some(ty) = self.path_type(at, *single, node.span) {
                        if self.t.types.is_size(ty) {
                            self.error(node.span, format!("`{name}` is a size, not a type"));
                            return Ty::ERROR;
                        }
                        if let TyKind::Struct(id) = *self.t.types.kind(ty)
                            && self.struct_params.contains_key(&id)
                            && Some(ty) != self.self_ty
                        {
                            let message = format!(
                                "`{name}` is generic: give its type arguments, as in `{name}<…>`"
                            );
                            self.error(node.span, message);
                            return Ty::ERROR;
                        }
                        return ty;
                    }
                    if at.is_none() && (name == "Option" || name == "Result") {
                        let example = if name == "Option" {
                            "Option<Int>"
                        } else {
                            "Result<Int, String>"
                        };
                        let message =
                            format!("`{name}` needs its type arguments, as in `{example}`");
                        self.error(node.span, message);
                        return Ty::ERROR;
                    }
                }
                // `T::Result`, `Self::Result`: an associated type.
                if at.is_none()
                    && let [base, name] = *rest
                    && let Some(base_ty) = self.path_type(None, base, node.span)
                {
                    return self.assoc_type(base_ty, name, node.span);
                }
                let text = self.path_text(segments);
                let message = format!("cannot find the type `{text}`");
                let first = ast.list(segments)[0];
                let help = self.std_help(first);
                let import = self.std_import_edit(first);
                let d = self.error(node.span, message);
                d.help = help;
                if let Some((use_stmt, insert_span)) = import {
                    d.push_suggestion(
                        format!("import `{use_stmt}`"),
                        Applicability::MachineApplicable,
                        insert_span,
                        format!("{use_stmt}\n"),
                    );
                }
                Ty::ERROR
            }
        }
    }
}

// Function bodies and statements.
impl<'a> Checker<'a> {
    fn check_bodies(&mut self) {
        let ast = self.ast;
        // Check module-level `const` initialisers.
        let const_items: Vec<(ItemId, ConstInfo)> = self
            .t
            .consts
            .iter()
            .map(|(&id, &info)| (id, info))
            .collect();
        for (_item, info) in const_items {
            self.module = info.module;
            self.type_params.clear();
            self.self_ty = None;
            self.ret = info.ty;
            self.scope.clear();
            self.loop_stack.clear();
            self.runs = 0;
            self.expr(info.value, Expect::Ty(info.ty));
        }
        for (index, decl) in ast.all_fns().iter().enumerate() {
            let f = FnId::from_index(index);
            let Some(body) = decl.body else { continue };
            self.current_fn = Some(f);
            self.module = self.t.fn_modules[f.index()];
            self.type_params = self.fn_type_params(f);
            let info = self.t.fns[index].clone();
            self.self_ty = info
                .owner
                .map(|id| self.t.types.struct_ty(id))
                .or(info.self_ty);
            let active_constraints = self.fn_constraints.get(&f).cloned();
            let mut added_bounds: Vec<(Ty, usize)> = Vec::new();
            let mut added_assoc: Vec<(Ty, TraitId, Vec<Ty>, Symbol)> = Vec::new();
            if let Some(ref c) = active_constraints {
                if !c.eq_from.is_empty() {
                    for (_, ty) in &mut self.type_params {
                        *ty = self.t.types.subst(*ty, &c.eq_from, &c.eq_to);
                    }
                    if let Some(s) = self.self_ty {
                        self.self_ty = Some(self.t.types.subst(s, &c.eq_from, &c.eq_to));
                    }
                }
                self.active_extra_copy = c.extra_copy.clone();
                for (p, trait_id, args, fixed) in &c.extra_bounds {
                    let entry = self.param_bounds.entry(*p).or_default();
                    let prev_len = entry.len();
                    entry.push((*trait_id, args.clone()));
                    added_bounds.push((*p, prev_len));
                    for &(name, ty) in fixed {
                        let key = (*p, *trait_id, args.clone(), name);
                        if !self.param_assoc.contains_key(&key) {
                            self.param_assoc.insert(key.clone(), ty);
                            added_assoc.push(key);
                        }
                    }
                }
            }
            self.ret = match &active_constraints {
                Some(c) if !c.eq_from.is_empty() => {
                    self.t.types.subst(info.sig.ret, &c.eq_from, &c.eq_to)
                }
                _ => info.sig.ret,
            };
            self.scope.clear();
            self.loop_stack.clear();
            self.runs = 0;

            if let (Some(receiver), Some(self_ty)) = (decl.receiver, self.self_ty) {
                let ty = match receiver.kind {
                    OwnKind::Mv => self_ty,
                    OwnKind::Ref => self.t.types.reference(false, self_ty),
                    OwnKind::Mut => self.t.types.reference(true, self_ty),
                };
                self.t.fns[f.index()].receiver_ty = Some(ty);
                // `self` is only interned if some body uses it; if none does, no body can
                // refer to it, so it needs no local.
                if let Some(name) = self.ast.symbols.get("self") {
                    let local = self.declare(name, ty, false, receiver.span);
                    self.t.fns[f.index()].self_local = Some(local);
                }
            }
            let mut params = Vec::new();
            for (param, &ty) in ast.list(decl.params).iter().zip(&info.sig.params) {
                if params
                    .iter()
                    .any(|&l: &LocalId| self.t.local(l).name == param.name)
                {
                    let message = format!(
                        "the parameter `{}` is declared twice",
                        self.name(param.name)
                    );
                    self.error(param.span, message);
                }
                let ty = match &active_constraints {
                    Some(c) if !c.eq_from.is_empty() => {
                        self.t.types.subst(ty, &c.eq_from, &c.eq_to)
                    }
                    _ => ty,
                };
                params.push(self.declare(param.name, ty, false, param.span));
            }
            self.t.fns[f.index()].params = params;

            if self.ret == Ty::UNIT {
                self.block(body, Expect::Discard);
            } else {
                let ty = self.block(body, Expect::Ty(self.ret));
                let block = ast.block(body);
                let has_tail = matches!(
                    ast.list(block.stmts).last().map(|&s| ast.stmt(s).kind),
                    Some(StmtKind::Expr { semi: false, .. })
                );
                if !has_tail && !self.t.types.is_wildcard(ty) {
                    let message = format!(
                        "`{}` must return {}, but its body ends without a value",
                        self.name(decl.name),
                        self.show(self.ret)
                    );
                    let span = Span::new(block.span.end.saturating_sub(1), block.span.end);
                    self.error(span, message)
                        .with_label_mut(decl.name_span, "declared here");
                }
            }
            // Restore any temporary method-scoped `where` bounds.
            self.active_extra_copy.clear();
            for (p, prev_len) in added_bounds.into_iter().rev() {
                if let Some(list) = self.param_bounds.get_mut(&p) {
                    list.truncate(prev_len);
                }
            }
            for key in added_assoc {
                self.param_assoc.remove(&key);
            }
        }
        self.self_ty = None;
    }

    fn declare(&mut self, name: Symbol, ty: Ty, mutable: bool, span: Span) -> LocalId {
        let id = LocalId(self.t.locals.len() as u32);
        self.t.locals.push(Local {
            name,
            ty,
            mutable,
            span,
        });
        self.scope.push((name, id));
        id
    }

    /// Looks up a local variable by `name`, automatically recording captures when crossing
    /// one or more active closure boundaries.
    fn lookup(&mut self, name: Symbol, span: Span) -> Option<LocalId> {
        let pos = self.scope.iter().rposition(|&(n, _)| n == name)?;
        let mut local = self.scope[pos].1;
        if self.closure_stack.is_empty() {
            return Some(local);
        }
        // Find the outermost active closure whose scope starts after `pos`.
        let first_crossed = self
            .closure_stack
            .iter()
            .position(|ctx| pos < ctx.scope_mark);
        let Some(start_idx) = first_crossed else {
            return Some(local);
        };
        for depth in start_idx..self.closure_stack.len() {
            if let Some(&(_, inner, _, _)) = self.closure_stack[depth]
                .captures
                .iter()
                .find(|&&(outer, ..)| outer == local)
            {
                local = inner;
                continue;
            }
            let outer_info = self.t.locals[local.index()];
            let inner = LocalId(self.t.locals.len() as u32);
            self.t.locals.push(Local {
                name: outer_info.name,
                ty: outer_info.ty,
                mutable: outer_info.mutable,
                span,
            });
            self.closure_stack[depth]
                .captures
                .push((local, inner, outer_info.ty, span));
            local = inner;
        }
        Some(local)
    }

    /// Checks a block. Its type is its tail expression's, `()` without one, or `Never` if it
    /// ends in `return`, `break` or `continue`.
    fn block(&mut self, id: BlockId, expect: Expect) -> Ty {
        let ast = self.ast;
        let mark = self.scope.len();
        let stmts = ast.list(ast.block(id).stmts);
        let mut ty = Ty::UNIT;
        let mut diverges = false;
        for (i, &stmt) in stmts.iter().enumerate() {
            let last = i + 1 == stmts.len();
            match ast.stmt(stmt).kind {
                StmtKind::Expr { expr, semi: false } if last => {
                    ty = self.expr(expr, expect);
                }
                _ => {
                    if self.stmt(stmt) {
                        diverges = true;
                    }
                }
            }
        }
        self.scope.truncate(mark);
        if diverges && ty == Ty::UNIT {
            return Ty::NEVER;
        }
        if expect == Expect::Discard && ty != Ty::NEVER {
            return Ty::UNIT;
        }
        ty
    }

    /// Checks a statement, returning whether control never continues past it.
    fn stmt(&mut self, id: StmtId) -> bool {
        let ast = self.ast;
        let stmt = *ast.stmt(id);
        match stmt.kind {
            StmtKind::Let {
                mutable,
                pat,
                ty,
                init,
            } => {
                let annotated = ty.map(|t| self.resolve_type(t));
                let expect = annotated.map_or(Expect::None, Expect::Ty);
                let init_ty = self.expr(init, expect);
                self.bind(pat, annotated.unwrap_or(init_ty), mutable);
                if self.refutable(pat) {
                    let span = ast.pat(pat).span;
                    self.error(
                        span,
                        "this pattern might not match, so it cannot be used in `let`",
                    )
                    .help = Some("use `match` to handle every case".into());
                }
                false
            }
            StmtKind::Assign { op, place, value } => {
                let place_ty = self.expr(place, Expect::None);
                let target = self.t.types.deref(place_ty);
                match op {
                    AssignOp::Assign => {
                        self.expr(value, Expect::Ty(target));
                    }
                    AssignOp::Compound(op) => {
                        // `a += b` on a type of the program's own calls `AddAssign`, recorded
                        // on the place.
                        if let Some(index) = op_index(op, true)
                            && self
                                .operator(
                                    place,
                                    index,
                                    0,
                                    OPS[index].word,
                                    place,
                                    place_ty,
                                    &[value],
                                    stmt.span,
                                )
                                .is_some()
                        {
                            if self.t.callees[place.index()].is_some() {
                                self.t.assign_values.insert(place, value);
                            }
                            return false;
                        }
                        let value_ty = self.expr(value, Expect::Hint(target));
                        let result = self.binary_type(op, target, value_ty, stmt.span);
                        if !self.t.types.is_wildcard(result) && result != target {
                            let message = format!(
                                "`{}=` on {} gives {}, which cannot be stored back",
                                op.as_str(),
                                self.show(target),
                                self.show(result)
                            );
                            self.error(stmt.span, message);
                        }
                    }
                }
                false
            }
            StmtKind::Return(value) if self.runs > 0 || self.in_with > 0 || self.in_adj > 0 => {
                if let Some(value) = value {
                    self.expr(value, Expect::None);
                }
                if self.runs > 0 {
                    self.error(stmt.span, "`return` cannot leave a `sample` run")
                        .help = Some("the run's result is its block's last expression".into());
                } else if self.in_adj > 0 {
                    self.error(stmt.span, "`return` cannot leave an `adj` block");
                } else {
                    self.error(stmt.span, "`return` cannot leave a `with`/`do` block")
                        .help = Some("yield the value from the `do` block instead".into());
                }
                true
            }
            StmtKind::Return(value) => {
                if let Some(ctx) = self.closure_stack.last()
                    && ctx.unannotated_ret
                {
                    let val_ty = match value {
                        Some(v) => self.expr(v, Expect::None),
                        None => Ty::UNIT,
                    };
                    let prev = self.closure_stack.last().and_then(|c| c.inferred_ret);
                    if let Some(prev) = prev {
                        if !self.t.types.is_wildcard(val_ty)
                            && !self.t.types.is_wildcard(prev)
                            && val_ty != prev
                        {
                            let msg = format!(
                                "mismatched return types in closure: expected {}, found {}",
                                self.show(prev),
                                self.show(val_ty)
                            );
                            self.error(stmt.span, msg);
                        }
                    } else if !self.t.types.is_wildcard(val_ty)
                        && let Some(ctx) = self.closure_stack.last_mut()
                    {
                        ctx.inferred_ret = Some(val_ty);
                    }
                    return true;
                }
                match value {
                    Some(value) => {
                        self.expr(value, Expect::Ty(self.ret));
                    }
                    None if self.ret != Ty::UNIT => {
                        let message = format!("this function must return {}", self.show(self.ret));
                        self.error(stmt.span, message);
                    }
                    None => {}
                }
                true
            }
            StmtKind::Break(value) => {
                if let Some(ctx) = self.loop_stack.last().copied() {
                    if let Some(val) = value {
                        if !ctx.can_value {
                            self.error(
                                stmt.span,
                                "`break` with a value is only allowed in a `loop`",
                            );
                            self.expr(val, Expect::None);
                        } else {
                            let expect = ctx.ty.map(Expect::Ty).unwrap_or(ctx.expect);
                            let ty = self.expr(val, expect);
                            let ctx = self.loop_stack.last_mut().expect("in loop");
                            if ctx.ty.is_none() && !self.t.types.is_wildcard(ty) {
                                ctx.ty = Some(ty);
                            }
                        }
                    } else if ctx.can_value {
                        let ctx = self.loop_stack.last_mut().expect("in loop");
                        if let Some(prev) = ctx.ty
                            && prev != Ty::UNIT
                            && !self.t.types.is_wildcard(prev)
                        {
                            let message = format!(
                                "`break` without a value yields `()`, but an earlier `break` yielded {}",
                                self.show(prev)
                            );
                            self.error(stmt.span, message);
                        } else {
                            ctx.ty = Some(Ty::UNIT);
                        }
                    }
                } else {
                    self.error(stmt.span, "`break` outside a loop");
                    if let Some(val) = value {
                        self.expr(val, Expect::None);
                    }
                }
                true
            }
            StmtKind::Continue => {
                if self.loop_stack.is_empty() {
                    self.error(stmt.span, "`continue` outside a loop");
                }
                true
            }
            StmtKind::Assert { cond, msg } => {
                self.expr(cond, Expect::Ty(Ty::BOOL));
                if let Some(m) = msg {
                    self.expr(m, Expect::Ty(Ty::STRING));
                }
                false
            }
            StmtKind::Expr { expr, .. } => self.expr(expr, Expect::Discard) == Ty::NEVER,
        }
    }

    fn bind(&mut self, pat: PatId, ty: Ty, mutable: bool) {
        let ast = self.ast;
        let node = *ast.pat(pat);
        self.t.pat_types[pat.index()] = ty;
        match node.kind {
            PatKind::Variant { path, data } => self.bind_variant(pat, path, data, ty, mutable),
            PatKind::Literal(literal) => {
                let fits = match literal {
                    _ if self.t.types.is_wildcard(ty) => true,
                    PatLiteral::Int(v) => {
                        ty == Ty::INT
                            || (ty == Ty::BIT && (v == 0 || v == 1))
                            || ty.width().is_some_and(|w| w.holds(i128::from(v)))
                    }
                    PatLiteral::Bool(_) => ty == Ty::BOOL,
                    PatLiteral::Str(_) => ty == Ty::STRING,
                };
                if !fits {
                    let message = format!("this pattern cannot match {}", self.show(ty));
                    self.error(node.span, message);
                }
            }
            PatKind::Name(name) => {
                // Matching a lent value: names of parts that can't be copied are references.
                let ty = match self.lent_bindings {
                    Some(lent_mut)
                        if !self.t.types.is_wildcard(ty)
                            && self.t.types.linearity(ty) != Kind::Copyable =>
                    {
                        self.t.types.reference(lent_mut, ty)
                    }
                    _ => ty,
                };
                let local = self.declare(name, ty, mutable, node.span);
                self.t.pat_locals[pat.index()] = Some(local);
            }
            PatKind::Wildcard => {}
            PatKind::Tuple(pats) => {
                let pats = ast.list(pats);
                let elems = match self.t.types.kind(ty) {
                    TyKind::Tuple(elems) if elems.len() == pats.len() => elems.clone(),
                    _ if self.t.types.is_wildcard(ty) => vec![Ty::ERROR; pats.len()].into(),
                    _ => {
                        let message = format!(
                            "this pattern takes a tuple of {}, but the value is {}",
                            pats.len(),
                            self.show(ty)
                        );
                        self.error(node.span, message);
                        vec![Ty::ERROR; pats.len()].into()
                    }
                };
                for (&pat, &ty) in pats.iter().zip(elems.iter()) {
                    self.bind(pat, ty, mutable);
                }
            }
            PatKind::Array(pats) => {
                let pats = ast.list(pats);
                let elem = match *self.t.types.kind(ty) {
                    TyKind::Array(elem, len) if len as usize == pats.len() => elem,
                    _ if self.t.types.is_wildcard(ty) => Ty::ERROR,
                    _ => {
                        let message = format!(
                            "this pattern takes an array of {}, but the value is {}",
                            pats.len(),
                            self.show(ty)
                        );
                        self.error(node.span, message);
                        Ty::ERROR
                    }
                };
                for &pat in pats {
                    self.bind(pat, elem, mutable);
                }
            }
            PatKind::Or(alts) => {
                let alts = ast.list(alts);
                let Some((&first, rest)) = alts.split_first() else {
                    return;
                };
                let mark = self.scope.len();
                self.bind(first, ty, mutable);
                let expected: Vec<(Symbol, LocalId, Ty)> = self.scope[mark..]
                    .iter()
                    .map(|&(name, local)| (name, local, self.t.local(local).ty))
                    .collect();
                for &alt in rest {
                    let alt_mark = self.scope.len();
                    self.bind(alt, ty, mutable);
                    let got: Vec<(Symbol, LocalId, Ty)> = self.scope[alt_mark..]
                        .iter()
                        .map(|&(name, local)| (name, local, self.t.local(local).ty))
                        .collect();
                    self.scope.truncate(alt_mark);
                    // Verify identical binding set and types, and remap `pat_locals` in `alt`
                    // onto the first alternative's `LocalId`s.
                    let mut remap: FxHashMap<LocalId, LocalId> = FxHashMap::default();
                    for &(name, first_local, first_ty) in &expected {
                        match got.iter().find(|&&(n, _, _)| n == name) {
                            Some(&(_, alt_local, alt_ty)) => {
                                if first_ty != alt_ty
                                    && !self.t.types.is_wildcard(first_ty)
                                    && !self.t.types.is_wildcard(alt_ty)
                                {
                                    let n = self.name(name).to_string();
                                    let message = format!(
                                        "variable `{n}` is bound with different types across `|` alternatives: {} vs {}",
                                        self.show(first_ty),
                                        self.show(alt_ty)
                                    );
                                    self.error(ast.pat(alt).span, message);
                                }
                                remap.insert(alt_local, first_local);
                            }
                            None => {
                                let n = self.name(name).to_string();
                                self.error(
                                    ast.pat(alt).span,
                                    format!("variable `{n}` is not bound in all `|` alternatives"),
                                );
                            }
                        }
                    }
                    for &(name, _, _) in &got {
                        if !expected.iter().any(|&(n, _, _)| n == name) {
                            let n = self.name(name).to_string();
                            self.error(
                                ast.pat(alt).span,
                                format!("variable `{n}` is not bound in all `|` alternatives"),
                            );
                        }
                    }
                    if !remap.is_empty() {
                        self.remap_pat_locals(alt, &remap);
                    }
                }
            }
        }
    }

    /// Rewrites `pat_locals` inside `pat` using `remap` so every `|` alternative binds to the
    /// same `LocalId`s as the first alternative.
    fn remap_pat_locals(&mut self, pat: PatId, remap: &FxHashMap<LocalId, LocalId>) {
        let ast = self.ast;
        match ast.pat(pat).kind {
            PatKind::Name(_) => {
                if let Some(local) = self.t.pat_locals[pat.index()]
                    && let Some(&target) = remap.get(&local)
                {
                    self.t.pat_locals[pat.index()] = Some(target);
                }
            }
            PatKind::Tuple(ps) | PatKind::Array(ps) | PatKind::Or(ps) => {
                for &p in ast.list(ps) {
                    self.remap_pat_locals(p, remap);
                }
            }
            PatKind::Variant { data, .. } => match data {
                PatData::None => {}
                PatData::Tuple(ps) => {
                    for &p in ast.list(ps) {
                        self.remap_pat_locals(p, remap);
                    }
                }
                PatData::Fields { fields, .. } => {
                    for f in ast.list(fields) {
                        if let Some(p) = f.pat {
                            self.remap_pat_locals(p, remap);
                        }
                    }
                }
            },
            PatKind::Wildcard | PatKind::Literal(_) => {}
        }
    }

    /// `Enum::Variant`, and the patterns for its data.
    fn bind_variant(
        &mut self,
        pat: PatId,
        path: List<Symbol>,
        data: PatData,
        ty: Ty,
        mutable: bool,
    ) {
        let ast = self.ast;
        let span = ast.pat(pat).span;
        let (at, segments) = self.qualify(path, span).unwrap_or((None, &[]));
        let found = match *segments {
            [enum_name, name] => self.path_type(at, enum_name, span).map(|t| (t, name)),
            [name] if at.is_none() => {
                let text = self.name(name).to_string();
                let bare = match *self.t.types.kind(ty) {
                    TyKind::Struct(s) => self.t.types.structs[s.index()].bare,
                    _ => false,
                };
                if bare && self.variant_index(ty, name).is_some() {
                    Some((ty, name))
                } else if BARE_VARIANTS.contains(&text.as_str()) {
                    if !self.t.types.is_wildcard(ty) {
                        let owner = self.bare_owner(name);
                        let message = format!(
                            "`{text}` is a variant of `{owner}`, but the value is {}",
                            self.show(ty)
                        );
                        self.error(span, message);
                    }
                    None
                } else {
                    let message = format!("cannot find the variant `{text}`");
                    self.error(span, message).help = Some(format!(
                        "write its enum's name before it, as in `Outcome::{text}`"
                    ));
                    None
                }
            }
            _ => None,
        };
        let Some((enum_ty, name)) = found else {
            self.bind_data_wildcard(data, mutable);
            return;
        };
        // `Maybe::Just(x)` names the generic enum; the value is one of its instances.
        let enum_ty = match (self.struct_of(enum_ty), self.struct_of(ty)) {
            (Some(e), Some(v))
                if self.struct_params.contains_key(&e)
                    && self.t.types.structs[v.index()].template == Some(e) =>
            {
                ty
            }
            _ => enum_ty,
        };
        if !self.t.types.is_wildcard(ty) && enum_ty != ty {
            let message = format!(
                "this pattern is {}, but the value is {}",
                self.show(enum_ty),
                self.show(ty)
            );
            self.error(span, message);
            self.bind_data_wildcard(data, mutable);
            return;
        }
        let Some(index) = self.variant_index(enum_ty, name) else {
            let message = format!(
                "{} has no variant `{}`",
                self.show(enum_ty),
                self.name(name)
            );
            self.error(span, message);
            self.bind_data_wildcard(data, mutable);
            return;
        };
        self.t.pat_variants[pat.index()] = Some(index);
        let variant = self.t.types.variants(enum_ty).expect("an enum")[index as usize].clone();
        let path_text = self.path_text(path);
        match data {
            PatData::None => {
                if !variant.data.is_empty() {
                    let message = if variant.named {
                        format!("`{path_text}` holds data; take it with `{path_text} {{ .. }}`")
                    } else {
                        let blanks = vec!["_"; variant.data.len()].join(", ");
                        format!("`{path_text}` holds data; take it with `{path_text}({blanks})`")
                    };
                    self.error(span, message);
                }
            }
            PatData::Tuple(pats) => {
                let pats = ast.list(pats);
                if variant.named || pats.len() != variant.data.len() {
                    let message = if variant.named {
                        format!("`{path_text}` has named fields; write `{path_text} {{ … }}`")
                    } else if variant.data.is_empty() {
                        format!("`{path_text}` holds nothing to match")
                    } else {
                        format!(
                            "`{path_text}` holds {} value{}, but the pattern has {}",
                            variant.data.len(),
                            if variant.data.len() == 1 { "" } else { "s" },
                            pats.len()
                        )
                    };
                    self.error(span, message);
                    self.bind_data_wildcard(data, mutable);
                    return;
                }
                for (&p, &ty) in pats.iter().zip(&variant.data) {
                    self.bind(p, ty, mutable);
                }
            }
            PatData::Fields { fields, rest } => {
                if !variant.named {
                    let message = format!("`{path_text}` has no named fields");
                    self.error(span, message);
                    self.bind_data_wildcard(data, mutable);
                    return;
                }
                let mut seen = Vec::new();
                for field in ast.list(fields) {
                    let Some(i) = variant.names.iter().position(|&n| n == field.name) else {
                        let message =
                            format!("`{path_text}` has no field `{}`", self.name(field.name));
                        self.error(field.span, message);
                        if let Some(p) = field.pat {
                            self.bind(p, Ty::ERROR, mutable);
                        }
                        continue;
                    };
                    seen.push(field.name);
                    if let Some(p) = field.pat {
                        self.bind(p, variant.data[i], mutable);
                    }
                }
                let missing: Vec<&str> = variant
                    .names
                    .iter()
                    .filter(|n| !seen.contains(n))
                    .map(|&n| self.name(n))
                    .collect();
                if !rest && !missing.is_empty() {
                    let message = format!("missing fields: `{}`", missing.join("`, `"));
                    self.error(span, message).help =
                        Some("name them, or end the pattern with `..` to ignore the rest".into());
                }
            }
        }
    }

    /// Checks the sub-patterns of a variant's data against unknown types, so names in them
    /// are still declared.
    fn bind_data_wildcard(&mut self, data: PatData, mutable: bool) {
        match data {
            PatData::None => {}
            PatData::Tuple(pats) => {
                for &p in self.ast.list(pats) {
                    self.bind(p, Ty::ERROR, mutable);
                }
            }
            PatData::Fields { fields, .. } => {
                for field in self.ast.list(fields) {
                    if let Some(p) = field.pat {
                        self.bind(p, Ty::ERROR, mutable);
                    }
                }
            }
        }
    }

    /// Whether `pat` can fail to match a value of its type.
    fn refutable(&self, pat: PatId) -> bool {
        let ast = self.ast;
        match ast.pat(pat).kind {
            PatKind::Name(_) | PatKind::Wildcard => false,
            PatKind::Tuple(pats) | PatKind::Array(pats) => {
                ast.list(pats).iter().any(|&p| self.refutable(p))
            }
            PatKind::Literal(_) | PatKind::Or(_) => true,
            PatKind::Variant { .. } => {
                let ty = self.t.pat_types[pat.index()];
                self.t.types.variants(ty).is_none_or(|v| v.len() > 1) || self.data_refutable(pat)
            }
        }
    }

    /// Whether a variant pattern's data patterns can fail to match.
    fn data_refutable(&self, pat: PatId) -> bool {
        let ast = self.ast;
        let PatKind::Variant { data, .. } = ast.pat(pat).kind else {
            return false;
        };
        match data {
            PatData::None => false,
            PatData::Tuple(pats) => ast.list(pats).iter().any(|&p| self.refutable(p)),
            PatData::Fields { fields, .. } => ast
                .list(fields)
                .iter()
                .filter_map(|f| f.pat)
                .any(|p| self.refutable(p)),
        }
    }
}

// Expressions.
impl<'a> Checker<'a> {
    /// Checks an expression, applying `expect`, and records its type.
    fn expr(&mut self, id: ExprId, expect: Expect) -> Ty {
        let ty = self.expr_kind(id, expect);
        self.t.expr_types[id.index()] = ty;
        match expect {
            Expect::Ty(want) => {
                self.coerce(id, ty, want);
                want
            }
            _ => ty,
        }
    }

    /// Makes a value of type `found` usable where `want` is expected, recording any implicit
    /// lend or dereference, or reports a mismatch.
    fn coerce(&mut self, id: ExprId, found: Ty, want: Ty) {
        // In a generic call, the parameters being inferred match what they are given.
        if !self.inference.is_empty() && self.t.types.has_params(want) {
            if self.bind_param(want, found) {
                return;
            }
            if let TyKind::Ref { mutable, inner } = *self.t.types.kind(want)
                && !matches!(self.t.types.kind(found), TyKind::Ref { .. })
                && self.bind_param(inner, found)
            {
                self.t.adjust[id.index()] = Adjust::Lend { mutable };
                return;
            }
        }
        let types = &self.t.types;
        if found == want || types.is_wildcard(found) || types.is_wildcard(want) {
            return;
        }
        let as_ref = |ty| match *types.kind(ty) {
            TyKind::Ref { mutable, inner } => Some((mutable, inner)),
            _ => None,
        };
        let adjust = match (as_ref(found), as_ref(want)) {
            (_, Some((mutable, inner))) if inner == found => Some(Adjust::Lend { mutable }),
            (Some((true, a)), Some((false, b))) if a == b => Some(Adjust::None),
            (Some((_, inner)), _) if inner == want => Some(Adjust::Deref),
            _ => None,
        };
        let adjust = match adjust {
            Some(adjust) => adjust,
            None => {
                let span = self.ast.expr(id).span;
                // In a generic call, what is known of the parameters so far.
                let want = self.known(want);
                let message = format!(
                    "mismatched types: expected {}, found {}",
                    self.show(want),
                    self.show(found)
                );
                let hint = (found == Ty::INT
                    && want == Ty::FLOAT
                    && matches!(self.ast.expr(id).kind, ExprKind::Int(_)))
                .then(|| "write it as a float, such as `1.0`".to_string());
                let diagnostic = self.error(span, message);
                diagnostic.help = hint;
                return;
            }
        };
        self.t.adjust[id.index()] = adjust;
    }

    fn expr_kind(&mut self, id: ExprId, expect: Expect) -> Ty {
        let ast = self.ast;
        let expr = *ast.expr(id);
        match expr.kind {
            ExprKind::Error => Ty::ERROR,
            ExprKind::Int(value) => self.int_literal(Some(value), expect, expr.span),
            ExprKind::BigInt => self.int_literal(None, expect, expr.span),
            ExprKind::Float(_) => match expect.ty().map(|t| self.t.types.deref(t)) {
                Some(t @ (Ty::F32 | Ty::COMPLEX | Ty::C32)) => t,
                _ => Ty::FLOAT,
            },
            ExprKind::Imag(_) => match expect.ty().map(|t| self.t.types.deref(t)) {
                Some(Ty::C32) => Ty::C32,
                _ => Ty::COMPLEX,
            },
            ExprKind::Str(parts) => self.string(parts),
            ExprKind::Bool(_) => Ty::BOOL,
            ExprKind::Ket { qubits, parts, .. } => {
                let Some(computed) = self.computed_labels(parts) else {
                    return Ty::ERROR;
                };
                let qubits = u64::from(qubits) + computed;
                if qubits == 1 {
                    Ty::QUBIT
                } else {
                    self.t.types.array(Ty::QUBIT, qubits)
                }
            }
            ExprKind::Name(name) => self.name_expr(id, name, expr.span),
            ExprKind::Path(segments) => self.path_value(id, segments, expect, expr.span),
            ExprKind::Unit => Ty::UNIT,
            ExprKind::Tuple(elems) => {
                let wanted: Option<Box<[Ty]>> =
                    expect.ty().and_then(|t| match self.t.types.kind(t) {
                        TyKind::Tuple(e) => Some(e.clone()),
                        _ => None,
                    });
                let elems: Box<[Ty]> = ast
                    .list(elems)
                    .iter()
                    .enumerate()
                    .map(|(i, &e)| {
                        let hint = wanted.as_ref().and_then(|w| w.get(i)).copied();
                        self.expr(e, hint.map_or(Expect::None, Expect::Hint))
                    })
                    .collect();
                self.t.types.intern(TyKind::Tuple(elems))
            }
            ExprKind::Array(elems) => self.array_expr(elems, expect, expr.span),
            ExprKind::ArrayRepeat { value, count } => {
                let elem_hint = expect.ty().and_then(|t| self.t.types.elem_of(t));
                let elem = self.expr(value, elem_hint.map_or(Expect::None, Expect::Hint));
                self.expr(count, Expect::Ty(Ty::INT));
                let len = self.size_expr(count).unwrap_or(Ty::ERROR);
                if self.t.types.linearity(elem) != crate::ty::Kind::Copyable
                    && !matches!(ast.expr(value).kind, ExprKind::Ket { .. })
                {
                    let span = ast.expr(value).span;
                    self.error(
                        span,
                        "only kets can be repeated: anything else would be copied",
                    )
                    .help =
                        Some("write the elements out, or repeat a ket such as `[|0>; 3]`".into());
                }
                self.t.types.sized_array(elem, len)
            }
            ExprKind::StructLit { path, fields } => self.struct_lit(path, fields, expr.span),
            ExprKind::Field { base, name } => {
                let base_ty = self.expr(base, Expect::None);
                let ty = self.t.types.deref(base_ty);
                if self.t.types.is_wildcard(ty) {
                    return Ty::ERROR;
                }
                if let Some(id) = self.struct_of(ty)
                    && let Some(index) = self.t.types.structs[id.index()]
                        .fields
                        .iter()
                        .position(|(n, _)| *n == name)
                {
                    self.field_visible(id, index, expr.span);
                    return self.t.types.structs[id.index()].fields[index].1;
                }
                let field_name = self.name(name).to_string();
                let is_zero_arg_method = prelude::method(&mut self.t.types, ty, &field_name)
                    .is_some_and(|(_, sig)| sig.receiver.is_some() && sig.params.is_empty());
                let complex_alias = if matches!(self.t.types.kind(ty), TyKind::Complex | TyKind::C32)
                {
                    match field_name.as_str() {
                        "real" => Some("re"),
                        "imag" => Some("im"),
                        _ => None,
                    }
                } else {
                    None
                };
                let message = format!("{} has no field `{field_name}`", self.show(ty));
                let d = self.error(expr.span, message);
                if is_zero_arg_method {
                    d.help = Some(format!(
                        "`{field_name}` is a method, not a field — call it as `.{field_name}()`"
                    ));
                    d.push_suggestion(
                        format!("call method `.{field_name}()`"),
                        Applicability::MachineApplicable,
                        Span::new(expr.span.end, expr.span.end),
                        "()",
                    );
                } else if let Some(method) = complex_alias {
                    d.help = Some(format!(
                        "`Complex` exposes real and imaginary parts as methods: `.{method}()`"
                    ));
                }
                Ty::ERROR
            }
            ExprKind::TupleIndex { base, index } => {
                let base_ty = self.expr(base, Expect::None);
                let ty = self.t.types.deref(base_ty);
                if let Some(elem) = self.tuple_elem(ty, index as usize) {
                    return elem;
                }
                if !self.t.types.is_wildcard(ty) {
                    let message = format!("{} has no element {index}", self.show(ty));
                    self.error(expr.span, message);
                }
                Ty::ERROR
            }
            ExprKind::Index { base, index } => {
                let base_ty = self.expr(base, Expect::None);
                self.expr(index, Expect::Ty(Ty::INT));
                let ty = self.t.types.deref(base_ty);
                if let Some(elem) = self.t.types.elem_of(ty) {
                    return elem;
                }
                if !self.t.types.is_wildcard(ty) {
                    let message = format!("{} cannot be indexed", self.show(ty));
                    self.error(expr.span, message);
                }
                Ty::ERROR
            }
            ExprKind::Call { callee, args } => self.call(id, callee, args, expect, expr.span),
            ExprKind::MethodCall {
                receiver,
                method,
                args,
            } => self.method_call(id, receiver, method, args, expr.span),
            ExprKind::Unary { op, operand } => {
                let hint = expect.ty().map_or(Expect::None, Expect::Hint);
                // `-128` is an `i8` although `128` alone is not.
                self.negating = op == UnaryOp::Neg
                    && matches!(ast.expr(operand).kind, ExprKind::Int(_) | ExprKind::BigInt);
                let ty = self.expr(operand, hint);
                self.negating = false;
                if matches!(op, UnaryOp::Neg | UnaryOp::BitNot)
                    && let index = if op == UnaryOp::Neg { NEG } else { BIT_NOT }
                    && let Some(ty) =
                        self.operator(id, index, 0, OPS[index].word, operand, ty, &[], expr.span)
                {
                    return ty;
                }
                let ty = self.t.types.deref(ty);
                let ok = match op {
                    UnaryOp::Neg => {
                        matches!(ty, Ty::INT | Ty::OBSERVABLE)
                            || ty.is_float()
                            || ty.is_complex()
                            || ty.width().is_some_and(|w| w.signed)
                    }
                    UnaryOp::BitNot => ty.is_integer() || ty == Ty::BIT,
                    UnaryOp::Not => ty == Ty::BOOL,
                };
                if ok || self.t.types.is_wildcard(ty) {
                    ty
                } else {
                    let word = match op {
                        UnaryOp::Neg => "-",
                        UnaryOp::BitNot => "~",
                        UnaryOp::Not => "not",
                    };
                    let message = format!("`{word}` cannot be applied to {}", self.show(ty));
                    self.error(expr.span, message);
                    Ty::ERROR
                }
            }
            ExprKind::Binary { op, lhs, rhs } => {
                // Type a literal side from the other side, so `m == 1` with `m: Bit` and
                // `x + 1` with `x: u8` work; arithmetic also takes the type expected of it,
                // so `let y: u8 = 1 + 2` does.
                use BinaryOp::*;
                let arithmetic = !matches!(op, Eq | NotEq | Lt | Le | Gt | Ge | And | Or);
                let outer = expect
                    .ty()
                    .map(|t| self.t.types.deref(t))
                    .filter(|&t| arithmetic && (t.is_number() || t.is_complex() || t == Ty::BIT))
                    .map_or(Expect::None, Expect::Hint);
                let (lhs_ty, rhs_ty) = if self.is_literal(lhs) {
                    let rhs_ty = self.expr(rhs, outer);
                    let hint = self.t.types.deref(rhs_ty);
                    (self.expr(lhs, Expect::Hint(hint)), rhs_ty)
                } else {
                    let lhs_ty = self.expr(lhs, outer);
                    if let Some(index) = op_index(op, false)
                        && let Some(ty) = self.operator(
                            id,
                            index,
                            op_fn_index(op),
                            op.as_str(),
                            lhs,
                            lhs_ty,
                            &[rhs],
                            expr.span,
                        )
                    {
                        return ty;
                    }
                    let hint = self.t.types.deref(lhs_ty);
                    (lhs_ty, self.expr(rhs, Expect::Hint(hint)))
                };
                let (lhs_ty, rhs_ty) = (self.t.types.deref(lhs_ty), self.t.types.deref(rhs_ty));
                self.binary_type(op, lhs_ty, rhs_ty, expr.span)
            }
            ExprKind::Own { kind, place } => {
                let ty = self.expr(place, Expect::None);
                match kind {
                    OwnKind::Mv => ty,
                    OwnKind::Ref | OwnKind::Mut => {
                        let mutable = kind == OwnKind::Mut;
                        let inner = match *self.t.types.kind(ty) {
                            // Lending a reference lends what it refers to.
                            TyKind::Ref { inner, .. } => inner,
                            _ => ty,
                        };
                        self.t.types.reference(mutable, inner)
                    }
                }
            }
            ExprKind::Adj(call) => {
                if let ExprKind::Block(body) = ast.expr(call).kind {
                    let outer_loops = std::mem::take(&mut self.loop_stack);
                    self.in_adj += 1;
                    self.block(body, Expect::Discard);
                    self.in_adj -= 1;
                    self.loop_stack = outer_loops;
                    Ty::UNIT
                } else {
                    self.expr(call, Expect::None)
                }
            }
            ExprKind::Try(inner) => self.try_expr(inner, expr.span),
            ExprKind::Closure {
                is_move,
                params,
                ret,
                body,
            } => self.closure_expr(id, is_move, params, ret, body, expect, expr.span),
            ExprKind::BraTest {
                qubits,
                parts,
                operand,
                ..
            } => {
                let computed = self.computed_labels(parts);
                let ty = self.expr(operand, Expect::None);
                let Some(computed) = computed else {
                    return Ty::BOOL;
                };
                let qubits = u64::from(qubits) + computed;
                let want = if qubits == 1 {
                    Ty::QUBIT
                } else {
                    self.t.types.array(Ty::QUBIT, qubits)
                };
                if ty != want && !self.t.types.is_wildcard(ty) {
                    let message = format!(
                        "this bra tests {qubits} qubit{}, so it needs {}, but the value is {}",
                        if qubits == 1 { "" } else { "s" },
                        self.show(want),
                        self.show(ty)
                    );
                    let span = self.ast.expr(operand).span;
                    self.error(span, message);
                }
                Ty::BOOL
            }
            ExprKind::PrepTest { prep, operand } => {
                let prep_ty = self.expr(prep, Expect::None);
                let qubits = |types: &Types, t: Ty| {
                    t == Ty::QUBIT || matches!(*types.kind(t), TyKind::Array(Ty::QUBIT, _))
                };
                let is_fn = matches!(self.t.callees[prep.index()], Some(Callee::Fn(_)));
                let valid = is_fn && qubits(&self.t.types, prep_ty);
                if !self.t.types.is_wildcard(prep_ty) && !valid {
                    let span = self.ast.expr(prep).span;
                    self.error(
                        span,
                        "a bra holds labels such as `<01|`, or a call to a function that prepares a `Qubit` or `[Qubit; N]`",
                    );
                }
                let ty = self.expr(operand, Expect::None);
                let ty = self.t.types.deref(ty);
                let wild = self.t.types.is_wildcard(ty) || self.t.types.is_wildcard(prep_ty);
                if !wild && valid && ty != prep_ty {
                    let message = format!(
                        "this bra's preparation makes {}, but the value is {}",
                        self.show(prep_ty),
                        self.show(ty)
                    );
                    let span = self.ast.expr(operand).span;
                    self.error(span, message);
                }
                Ty::BOOL
            }
            ExprKind::Overlap {
                bra,
                ket,
                observable,
                precision,
            } => {
                if let Some(precision) = precision {
                    self.expr(precision, Expect::Ty(Ty::FLOAT));
                }
                let bra_ty = self.preparation_type(bra);
                let ket_ty = self.preparation_type(ket);
                if let (Some(a), Some(b)) = (bra_ty, ket_ty)
                    && a != b
                {
                    let message = format!(
                        "both sides must prepare the same qubits: {} and {}",
                        self.show(a),
                        self.show(b)
                    );
                    self.error(expr.span, message);
                }
                if let Some(observable) = observable {
                    self.expr(observable, Expect::Ty(Ty::OBSERVABLE));
                }
                Ty::COMPLEX
            }
            ExprKind::Expectation {
                prep,
                observable,
                precision,
            } => {
                if let Some(precision) = precision {
                    self.expr(precision, Expect::Ty(Ty::FLOAT));
                }
                let ty = self.expr(prep, Expect::None);
                if !self.t.types.is_wildcard(ty) && !self.t.types.is_pure_quantum(ty) {
                    let message = format!(
                        "a preparation must produce qubits, but this produces {}",
                        self.show(ty)
                    );
                    let span = self.ast.expr(prep).span;
                    self.error(span, message);
                }
                self.expr(observable, Expect::Ty(Ty::OBSERVABLE));
                Ty::FLOAT
            }
            ExprKind::Block(block) => self.block(block, expect),
            ExprKind::Unsafe(block) => self.block(block, expect),
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => self.if_expr(cond, then, otherwise, expect, expr.span),
            ExprKind::Sample { shots, body } => self.sample(id, shots, body),
            ExprKind::Match { scrutinee, arms } => {
                self.match_expr(scrutinee, arms, expect, expr.span)
            }
            ExprKind::While { cond, body } => {
                self.condition(cond);
                self.loop_stack.push(LoopCtx {
                    can_value: false,
                    expect: Expect::None,
                    ty: None,
                });
                self.block(body, Expect::Discard);
                self.loop_stack.pop();
                Ty::UNIT
            }
            ExprKind::Loop(body) => {
                self.loop_stack.push(LoopCtx {
                    can_value: true,
                    expect,
                    ty: None,
                });
                self.block(body, Expect::Discard);
                let ctx = self.loop_stack.pop().expect("pushed");
                ctx.ty.unwrap_or(Ty::NEVER)
            }
            ExprKind::For {
                var,
                start,
                end,
                body,
                ..
            } => {
                self.expr(start, Expect::Ty(Ty::INT));
                self.expr(end, Expect::Ty(Ty::INT));
                let mark = self.scope.len();
                let local = self.declare(var, Ty::INT, false, expr.span);
                self.t.res[id.index()] = Res::Local(local);
                self.loop_stack.push(LoopCtx {
                    can_value: false,
                    expect: Expect::None,
                    ty: None,
                });
                self.block(body, Expect::Discard);
                self.loop_stack.pop();
                self.scope.truncate(mark);
                Ty::UNIT
            }
            ExprKind::ForEach { var, iter, body } => {
                let iter_ty = self.expr(iter, Expect::None);
                let base = self.t.types.deref(iter_ty);
                let elem_ty = if self.t.types.is_wildcard(base) {
                    Ty::ERROR
                } else {
                    match *self.t.types.kind(base) {
                        TyKind::Array(elem, _) | TyKind::SizedArray(elem, _) => {
                            if self.t.types.linearity(elem) != Kind::Copyable {
                                self.error(
                                    self.ast.expr(iter).span,
                                    "cannot iterate by value over an array of non-`Copy` elements",
                                )
                                .help = Some("iterate by index instead: `for i in 0..N`".into());
                            }
                            elem
                        }
                        TyKind::Vec(elem) => {
                            if self.t.types.linearity(elem) != Kind::Copyable {
                                self.error(
                                    self.ast.expr(iter).span,
                                    "cannot iterate by value over a `Vec` of non-`Copy` elements",
                                )
                                .help =
                                    Some("iterate by index instead: `for i in 0..v.len()`".into());
                            }
                            elem
                        }
                        _ => {
                            if let Some(iter_id) = self.t.types.iter_trait
                                && self.implements(base, TraitId(iter_id), None)
                            {
                                if matches!(
                                    *self.t.types.kind(iter_ty),
                                    TyKind::Ref { mutable: false, .. }
                                ) {
                                    self.error(
                                        self.ast.expr(iter).span,
                                        "cannot iterate over an immutable `ref` iterator because `Iterator::next` takes `mut self`",
                                    );
                                }
                                let next_fn = self.t.traits[iter_id as usize].fns[0];
                                self.t.callees[id.index()] = Some(Callee::Fn(next_fn));
                                self.record_call(id, next_fn, vec![base]);
                                let item_sym = self.t.traits[iter_id as usize].assoc[0].0;
                                let assoc = self.t.types.intern(TyKind::Assoc {
                                    base,
                                    trait_index: iter_id,
                                    args: Box::new([]),
                                    name: item_sym,
                                    copy: false,
                                });
                                self.resolve_assoc(assoc)
                            } else {
                                let message = format!(
                                    "{} cannot be iterated over in a `for` loop",
                                    self.show(base)
                                );
                                self.error(self.ast.expr(iter).span, message).help = Some(
                                    "iterate over a range (`0..n`), an array, a `Vec`, or a type implementing `std::iter::Iterator`".into(),
                                );
                                Ty::ERROR
                            }
                        }
                    }
                };
                let mark = self.scope.len();
                let local = self.declare(var, elem_ty, false, expr.span);
                self.t.res[id.index()] = Res::Local(local);
                self.loop_stack.push(LoopCtx {
                    can_value: false,
                    expect: Expect::None,
                    ty: None,
                });
                self.block(body, Expect::Discard);
                self.loop_stack.pop();
                self.scope.truncate(mark);
                Ty::UNIT
            }
            ExprKind::Ctrl { controls, body } => {
                for &control in ast.list(controls) {
                    let control = control.expr;
                    let ty = self.expr(control, Expect::None);
                    let ty = self.t.types.deref(ty);
                    if !self.t.types.is_wildcard(ty) && !self.t.types.is_pure_quantum(ty) {
                        let message = format!(
                            "`ctrl` needs qubits as controls, but this is {}",
                            self.show(ty)
                        );
                        let span = ast.expr(control).span;
                        let diagnostic = self.error(span, message);
                        if matches!(ty, Ty::BOOL | Ty::BIT) {
                            diagnostic.help =
                                Some("use `if` to branch on a classical value".into());
                        }
                    }
                }
                self.block(body, Expect::Discard);
                Ty::UNIT
            }
            ExprKind::With { with, body } => {
                let scope_mark = self.scope.len();
                let outer_loops = std::mem::take(&mut self.loop_stack);
                self.in_with += 1;
                // Statements of `with` stay in scope for `do`.
                for &stmt in ast.list(ast.block(with).stmts) {
                    self.stmt(stmt);
                }
                let ty = self.block(body, expect);
                self.in_with -= 1;
                self.loop_stack = outer_loops;
                self.scope.truncate(scope_mark);
                ty
            }
        }
    }

    fn array_of(&self, ty: Ty) -> Option<(Ty, u64)> {
        match *self.t.types.kind(ty) {
            TyKind::Array(elem, len) => Some((elem, len)),
            _ => None,
        }
    }

    fn struct_of(&self, ty: Ty) -> Option<StructId> {
        match *self.t.types.kind(ty) {
            TyKind::Struct(id) => Some(id),
            _ => None,
        }
    }

    fn tuple_elem(&self, ty: Ty, index: usize) -> Option<Ty> {
        match self.t.types.kind(ty) {
            TyKind::Tuple(elems) => elems.get(index).copied(),
            _ => None,
        }
    }

    /// `expr?`: unwraps `Option<T>` or `Result<T, E>`, returning early with `None` or `Err(e)`.
    fn try_expr(&mut self, inner: ExprId, span: Span) -> Ty {
        let ty = self.expr(inner, Expect::None);
        if self.runs > 0 {
            self.error(span, "`?` cannot be used inside a `sample` run");
        } else if self.in_with > 0 {
            self.error(span, "`?` cannot be used inside a `with`/`do` block");
        } else if self.in_adj > 0 {
            self.error(span, "`?` cannot be used inside an `adj` block");
        } else if self.closure_stack.last().is_some_and(|c| c.unannotated_ret) {
            self.error(
                span,
                "`?` inside a closure requires an explicit `Option` or `Result` return type",
            )
            .help =
                Some("annotate the closure's return type, e.g. `|x| -> Option<Int> { … }`".into());
            return Ty::ERROR;
        }
        if self.t.types.is_wildcard(ty) {
            return Ty::ERROR;
        }
        let option_id = self
            .ast
            .symbols
            .get("Option")
            .and_then(|s| self.std_enums.get(&s).copied());
        let result_id = self
            .ast
            .symbols
            .get("Result")
            .and_then(|s| self.std_enums.get(&s).copied());
        let enum_info = |t: Ty| -> Option<(Option<StructId>, Vec<Ty>)> {
            let TyKind::Struct(s) = *self.t.types.kind(t) else {
                return None;
            };
            let def = &self.t.types.structs[s.index()];
            Some((def.template, def.args.clone()))
        };
        let Some((tmpl, args)) = enum_info(ty) else {
            let message = format!(
                "`?` can only be applied to `Option` or `Result`, but this is {}",
                self.show(ty)
            );
            self.error(span, message);
            return Ty::ERROR;
        };
        if tmpl.is_some() && tmpl == option_id && args.len() == 1 {
            let ret_ok = enum_info(self.ret).is_some_and(|(rt, _)| rt == option_id);
            if !ret_ok && !self.t.types.is_wildcard(self.ret) {
                let message = format!(
                    "`?` on `Option` requires the enclosing function to return `Option<_>`, but it returns {}",
                    self.show(self.ret)
                );
                self.error(span, message);
            }
            return args[0];
        }
        if tmpl.is_some() && tmpl == result_id && args.len() == 2 {
            match enum_info(self.ret) {
                Some((rt, rargs)) if rt == result_id && rargs.len() == 2 => {
                    if rargs[1] != args[1]
                        && !self.t.types.is_wildcard(rargs[1])
                        && !self.t.types.is_wildcard(args[1])
                    {
                        let message = format!(
                            "`?` cannot convert error type {} to the function's error type {}",
                            self.show(args[1]),
                            self.show(rargs[1])
                        );
                        self.error(span, message);
                    }
                }
                _ if !self.t.types.is_wildcard(self.ret) => {
                    let message = format!(
                        "`?` on `Result` requires the enclosing function to return `Result<_, {}>`, but it returns {}",
                        self.show(args[1]),
                        self.show(self.ret)
                    );
                    self.error(span, message);
                }
                _ => {}
            }
            return args[0];
        }
        let message = format!(
            "`?` can only be applied to `Option` or `Result`, but this is {}",
            self.show(ty)
        );
        self.error(span, message);
        Ty::ERROR
    }

    fn name_expr(&mut self, id: ExprId, name: Symbol, span: Span) -> Ty {
        if let Some(local) = self.lookup(name, span) {
            self.t.res[id.index()] = Res::Local(local);
            return self.t.local(local).ty;
        }
        if let Some(size) = self.size_param(name) {
            self.t.res[id.index()] = Res::Size(size);
            return Ty::INT;
        }
        if let Some(item) = self.path_const(None, name, span) {
            self.t.res[id.index()] = Res::Const(item);
            return self.t.consts.get(&item).map_or(Ty::ERROR, |c| c.ty);
        }
        if let Ok(Some(FnRef::Fn(f))) = self.path_fn(None, name, span)
            && self.ast.function(f).extern_kind == ExternKind::CExport
        {
            self.t.res[id.index()] = Res::FnPtr(f);
            let sig = self.t.fns[f.index()].sig.clone();
            return self.t.types.extern_c_fn(sig.params, sig.ret);
        }
        let text = self.name(name).to_string();
        let message = if self.names(name, Ns::Value) {
            format!("`{text}` is a function; call it with `{text}(…)`")
        } else if self.names(name, Ns::Type)
            || self.std_types.contains_key(&name)
            || prelude::builtin_type(&text).is_some()
        {
            format!("`{text}` is a type, not a value")
        } else {
            format!("cannot find `{text}` in this scope")
        };
        self.error(span, message);
        Ty::ERROR
    }

    /// The type `name` names in the module `at`, or as written here when `at` is `None`,
    /// where it can also be `Self`, a built-in type or one of the prelude's.
    fn path_type(&mut self, at: Option<ModuleId>, name: Symbol, span: Span) -> Option<Ty> {
        let found = match at {
            None => {
                if let Some(&(_, ty)) = self.type_params.iter().rev().find(|&&(n, _)| n == name) {
                    return Some(ty);
                }
                let text = self.name(name);
                if let Some(ty) = prelude::builtin_type(text) {
                    return Some(ty);
                }
                if text == "Self" {
                    return self.self_ty;
                }
                self.scopes.lexical(self.module, name, Ns::Type)
            }
            Some(module) => self.scopes.qualified(self.module, module, name, Ns::Type),
        };
        let Some(binding) = self.found(found, name, span) else {
            // The prelude's types, which a module's own names take precedence over; `State`
            // is in `std::state`.
            let in_prelude = at.is_none() && resolve::std_module_of(self.name(name)).is_none();
            let id = *self.std_types.get(&name).filter(|_| in_prelude)?;
            return Some(self.t.types.struct_ty(id));
        };
        match binding {
            Binding::Item(item) => match self.item_structs[item.index()] {
                Some(id) => Some(self.t.types.struct_ty(id)),
                None => self.alias_type(item),
            },
            Binding::Std(text) => match text {
                "IoStream" => Some(Ty::IO_STREAM),
                "Stdin" => Some(Ty::STDIN),
                "TcpStream" => Some(Ty::TCP_STREAM),
                "TcpListener" => Some(Ty::TCP_LISTENER),
                _ => {
                    let id = *self.std_types.get(&self.ast.symbols.get(text)?)?;
                    Some(self.t.types.struct_ty(id))
                }
            },
            Binding::Module(_) | Binding::Fn(_) | Binding::Const(_) => None,
        }
    }

    /// Matches `found` against `want`, binding the type parameters being inferred that `want`
    /// mentions. Returns whether they match.
    fn bind_param(&mut self, want: Ty, found: Ty) -> bool {
        // Before comparing: a parameter can be given itself, as a struct's `T` is in its own
        // methods.
        if let Some(inference) = self.inference.last_mut()
            && let Some(i) = inference.params.iter().position(|&p| p == want)
        {
            return match inference.found[i] {
                None => {
                    inference.found[i] = Some(found);
                    true
                }
                Some(earlier) => {
                    earlier == found
                        || self.t.types.is_wildcard(earlier)
                        || self.t.types.is_wildcard(found)
                }
            };
        }
        let types = &self.t.types;
        if types.is_wildcard(found) {
            return true;
        }
        // The same type still binds the parameters being inferred in it: a generic function
        // calling itself gives its own `T` for `T`.
        if want == found
            && !self.inference.last().is_some_and(|inference| {
                types
                    .params_in(want)
                    .iter()
                    .any(|p| inference.params.contains(p))
            })
        {
            return true;
        }
        match (types.kind(want).clone(), types.kind(found).clone()) {
            (TyKind::Tuple(a), TyKind::Tuple(b)) if a.len() == b.len() => {
                a.iter().zip(b.iter()).all(|(&w, &f)| self.bind_param(w, f))
            }
            (TyKind::Array(w, n), TyKind::Array(f, m)) if n == m => self.bind_param(w, f),
            (TyKind::SizedArray(w, n), TyKind::SizedArray(f, m)) => {
                self.bind_param(w, f) && self.bind_param(n, m)
            }
            // `[Qubit; 4]` given for `[Qubit; N]`: `N` is 4.
            (TyKind::SizedArray(w, n), TyKind::Array(f, m)) => {
                let m = self.t.types.intern(TyKind::Size(m));
                self.bind_param(w, f) && self.bind_param(n, m)
            }
            (TyKind::Distribution(w), TyKind::Distribution(f))
            | (TyKind::Vec(w), TyKind::Vec(f)) => self.bind_param(w, f),
            (TyKind::SizeSum { .. }, _) => self.bind_size(want, found),
            (
                TyKind::SizeOp {
                    mul: a,
                    lhs: la,
                    rhs: ra,
                },
                TyKind::SizeOp {
                    mul: b,
                    lhs: lb,
                    rhs: rb,
                },
            ) if a == b => self.bind_param(la, lb) && self.bind_param(ra, rb),
            (
                TyKind::SizeOp {
                    mul: true,
                    lhs,
                    rhs,
                },
                TyKind::Size(n),
            ) => {
                let lhs = self.known(lhs);
                let rhs = self.known(rhs);
                match (self.t.types.kind(lhs), self.t.types.kind(rhs)) {
                    (&TyKind::Size(k), _) if k > 0 && n % k == 0 => {
                        let q = self.t.types.intern(TyKind::Size(n / k));
                        self.bind_param(rhs, q)
                    }
                    (_, &TyKind::Size(k)) if k > 0 && n % k == 0 => {
                        let q = self.t.types.intern(TyKind::Size(n / k));
                        self.bind_param(lhs, q)
                    }
                    _ => false,
                }
            }
            (
                TyKind::Ref {
                    mutable: a,
                    inner: w,
                },
                TyKind::Ref {
                    mutable: b,
                    inner: f,
                },
            ) if a == b => self.bind_param(w, f),
            (TyKind::Struct(a), TyKind::Struct(b)) => {
                let (da, db) = (&types.structs[a.index()], &types.structs[b.index()]);
                if da.template.unwrap_or(a) != db.template.unwrap_or(b)
                    || da.args.len() != db.args.len()
                {
                    return false;
                }
                let (wa, fa) = (da.args.clone(), db.args.clone());
                wa.iter().zip(&fa).all(|(&w, &f)| self.bind_param(w, f))
            }
            _ => false,
        }
    }

    /// `want`, a sum of sizes, given the size `found`: equal once the parameters already
    /// known are put in, or solved for the one still unknown, as `N` is 4 when `[Qubit; 5]`
    /// is given for `[Qubit; N + 1]` (`spec/types.md` §6).
    fn bind_size(&mut self, want: Ty, found: Ty) -> bool {
        let want = self.known(want);
        if want == found {
            return true;
        }
        let types = &self.t.types;
        let (Some((c, terms)), Some((d, mut rest))) =
            (types.size_parts(want), types.size_parts(found))
        else {
            return false;
        };
        let inference = self.inference.last();
        let (unknown, known): (Vec<_>, Vec<_>) = terms
            .into_iter()
            .partition(|(p, _)| inference.is_some_and(|i| i.params.contains(p)));
        let [(param, k)] = unknown[..] else {
            return false;
        };
        // What is left of `found` once the constant and the known terms are taken away must
        // be `k` times the unknown parameter: `c + k*param + known = d + rest`.
        let Some(mut constant) = d.checked_sub(c) else {
            return false;
        };
        for (p, j) in known {
            if let Some(at) = rest.iter().position(|&(q, _)| q == p) {
                let Some(left) = rest[at].1.checked_sub(j) else {
                    return false;
                };
                rest[at].1 = left;
            } else {
                let Some(neg) = j.checked_neg() else {
                    return false;
                };
                rest.push((p, neg));
            }
        }
        rest.retain(|&(_, j)| j != 0);
        if k == 0 || constant % k != 0 || rest.iter().any(|&(_, j)| j % k != 0) {
            return false;
        }
        constant /= k;
        for term in &mut rest {
            term.1 /= k;
        }
        match self.t.types.size_sum(constant, rest) {
            Some(value) => self.bind_param(param, value),
            None => false,
        }
    }

    /// `ty` with the type parameters being inferred that are already known replaced, so
    /// that literals take the type expected (`swap::<Bit>((0, 1))`).
    fn known(&mut self, ty: Ty) -> Ty {
        let Some(inference) = self.inference.last() else {
            return ty;
        };
        if inference.found.iter().all(Option::is_none) || !self.t.types.has_params(ty) {
            return ty;
        }
        let (from, to): (Vec<Ty>, Vec<Ty>) = inference
            .params
            .iter()
            .zip(&inference.found)
            .filter_map(|(&p, f)| Some((p, (*f)?)))
            .unzip();
        let ty = self.t.types.subst(ty, &from, &to);
        self.resolve_assoc(ty)
    }

    /// Runs `check` with `params` being inferred, starting from `given`, and returns what
    /// each was found to be, or `None` for one nothing determined.
    fn infer(
        &mut self,
        params: &[Ty],
        given: Vec<Option<Ty>>,
        check: impl FnOnce(&mut Self),
    ) -> Vec<Option<Ty>> {
        self.inference.push(Inference {
            params: params.to_vec(),
            found: given,
        });
        check(self);
        self.inference.pop().expect("pushed").found
    }

    /// The type arguments a generic call or literal ends with: what was found, with each
    /// parameter nothing determined reported and left unknown.
    fn settle(
        &mut self,
        params: &[Ty],
        mut found: Vec<Option<Ty>>,
        what: &str,
        span: Span,
    ) -> Vec<Ty> {
        self.found_from_bounds(params, &mut found);
        params
            .iter()
            .zip(found)
            .map(|(&p, found)| {
                found.unwrap_or_else(|| {
                    let message = format!(
                        "cannot tell what `{}` is in this {what}",
                        self.t.types.display(p, self.ast)
                    );
                    self.error(span, message).help =
                        Some("give it with `::<…>`, or a type annotation".into());
                    Ty::ERROR
                })
            })
            .collect()
    }

    /// Fills in parameters that only a bound's associated type fixes: `U` in
    /// `T: Add<T, Output = U>`, once `T` is known, is `T`'s `Output`.
    fn found_from_bounds(&mut self, params: &[Ty], found: &mut [Option<Ty>]) {
        if self.param_assoc.is_empty() || found.iter().all(Option::is_some) {
            return;
        }
        loop {
            let (from, to): (Vec<Ty>, Vec<Ty>) = params
                .iter()
                .zip(found.iter())
                .filter_map(|(&p, f)| Some((p, (*f)?)))
                .unzip();
            let fixed: Vec<(Ty, TraitId, Vec<Ty>, Symbol, Ty)> = self
                .param_assoc
                .iter()
                .filter(|&((p, ..), _)| from.contains(p))
                .map(|((p, t, args, name), &want)| (*p, *t, args.clone(), *name, want))
                .collect();
            let mut changed = false;
            for (p, trait_id, args, name, want) in fixed {
                let Some(slot) = params.iter().position(|&q| q == want) else {
                    continue;
                };
                if found[slot].is_some() {
                    continue;
                }
                let base = self.t.types.subst(p, &from, &to);
                let args: Vec<Ty> = args
                    .iter()
                    .map(|&a| self.t.types.subst(a, &from, &to))
                    .collect();
                // An argument still naming a parameter of this call is not known yet.
                let types = &self.t.types;
                if args
                    .iter()
                    .any(|&a| types.params_in(a).iter().any(|q| params.contains(q)))
                {
                    continue;
                }
                let copy = self.t.traits[trait_id.index()]
                    .assoc
                    .iter()
                    .any(|&(n, c)| n == name && c);
                let assoc = self.t.types.intern(TyKind::Assoc {
                    base,
                    trait_index: trait_id.0,
                    args: args.into(),
                    name,
                    copy,
                });
                let ty = self.resolve_assoc(assoc);
                if !matches!(self.t.types.kind(ty), TyKind::Assoc { .. }) {
                    found[slot] = Some(ty);
                    changed = true;
                }
            }
            if !changed {
                return;
            }
        }
    }

    /// Checks per-function `where` equality constraints (`R == C`, `T == Qubit`) and
    /// enclosing-parameter bounds (`where T: Copy`, `where T: Trait`) at a call site of `f`.
    fn check_fn_constraints(
        &mut self,
        f: FnId,
        params: &[Ty],
        args: &[Ty],
        callee: &str,
        span: Span,
    ) {
        let Some(c) = self.fn_constraints.get(&f).cloned() else {
            return;
        };
        for &p in &c.extra_copy {
            let arg = self.t.types.subst(p, params, args);
            let pname = self
                .t
                .types
                .as_param(p)
                .map(|id| self.t.types.params[id.index()].name);
            if !self.t.types.is_wildcard(arg)
                && self.t.types.linearity_assuming(arg, &self.active_extra_copy) != Kind::Copyable
                && pname.is_none_or(|n| !self.copy_inferred(arg, callee, n, span))
            {
                let label = pname.map_or_else(|| self.show(p), |n| self.name(n).to_string());
                let message = format!(
                    "`{callee}` needs `{label}: Copy`, but here `{label}` is {}",
                    self.show(arg)
                );
                self.error(span, message);
            }
        }
        for (p, trait_id, bound_args, fixed) in &c.extra_bounds {
            let arg = self.t.types.subst(*p, params, args);
            if self.t.types.is_wildcard(arg) {
                continue;
            }
            let trait_args: Vec<Ty> = bound_args
                .iter()
                .map(|&t| self.t.types.subst(t, params, args))
                .collect();
            if !self.implements(arg, *trait_id, Some(&trait_args))
                && !(trait_args.is_empty() && self.infer_bound(arg, *trait_id, span))
            {
                let trait_name = self.trait_text(*trait_id, &trait_args);
                let label = self
                    .t
                    .types
                    .as_param(*p)
                    .map_or_else(|| self.show(*p), |id| self.name(self.t.types.params[id.index()].name).to_string());
                let message = format!(
                    "`{callee}` needs `{label}: {trait_name}`, but {} does not implement `{trait_name}`",
                    self.show(arg)
                );
                self.error(span, message);
                continue;
            }
            for &(name, want) in fixed {
                let want = self.t.types.subst(want, params, args);
                let copy = self.t.traits[trait_id.index()]
                    .assoc
                    .iter()
                    .any(|&(n, c)| n == name && c);
                let found = self.t.types.intern(TyKind::Assoc {
                    base: arg,
                    trait_index: trait_id.0,
                    args: trait_args.clone().into(),
                    name,
                    copy,
                });
                let found = self.resolve_assoc(found);
                if !self.t.types.is_wildcard(found)
                    && !self.t.types.is_wildcard(want)
                    && found != want
                {
                    let trait_name = self.trait_text(*trait_id, &trait_args);
                    let message = format!(
                        "`{callee}` needs `{trait_name}<{} = {}>`, but for {} it is {}",
                        self.name(name),
                        self.show(want),
                        self.show(arg),
                        self.show(found)
                    );
                    self.error(span, message);
                }
            }
        }
        for &(lhs, rhs, _) in &c.eqs {
            let lhs_val = self.t.types.subst(lhs, params, args);
            let rhs_val = self.t.types.subst(rhs, params, args);
            if self.t.types.is_wildcard(lhs_val) || self.t.types.is_wildcard(rhs_val) {
                continue;
            }
            if lhs_val != rhs_val {
                let message = format!(
                    "`{callee}` requires `{} == {}`, but here they are {} and {}",
                    self.t.types.display(lhs, self.ast),
                    self.t.types.display(rhs, self.ast),
                    self.show(lhs_val),
                    self.show(rhs_val)
                );
                self.error(span, message);
            }
        }
    }

    /// Reports each type argument that does not meet its parameter's bound.
    fn check_bounds(&mut self, params: &[Ty], args: &[Ty], callee: &str, span: Span) {
        for (&p, &arg) in params.iter().zip(args) {
            let Some(id) = self.t.types.as_param(p) else {
                continue;
            };
            let def = self.t.types.params[id.index()];
            if def.copy
                && !self.t.types.is_wildcard(arg)
                && self.t.types.linearity_assuming(arg, &self.active_extra_copy) != Kind::Copyable
                && !self.copy_inferred(arg, callee, def.name, span)
            {
                let message = format!(
                    "`{callee}` needs `{}: Copy`, but here `{}` is {}",
                    self.name(def.name),
                    self.name(def.name),
                    self.show(arg)
                );
                self.error(span, message);
            }
            for (trait_id, bound_args) in self.param_bounds.get(&p).cloned().unwrap_or_default() {
                // `T: Oracle<N>`: the trait's arguments, in terms of the call's.
                let trait_args: Vec<Ty> = bound_args
                    .iter()
                    .map(|&t| self.t.types.subst(t, params, args))
                    .collect();
                if !self.implements(arg, trait_id, Some(&trait_args))
                    && !(trait_args.is_empty() && self.infer_bound(arg, trait_id, span))
                {
                    let trait_name = self.trait_text(trait_id, &trait_args);
                    if let Some((word, at)) = self.operator
                        && at == span
                        && let [rhs] = trait_args[..]
                    {
                        let message = format!(
                            "`{word}` cannot be applied to {} and {}: {} does not implement `{trait_name}`",
                            self.show(arg),
                            self.show(rhs),
                            self.show(arg)
                        );
                        self.error(span, message);
                        continue;
                    }
                    let message = format!(
                        "`{callee}` needs `{}: {trait_name}`, but {} does not implement `{trait_name}`",
                        self.name(def.name),
                        self.show(arg)
                    );
                    self.error(span, message);
                    continue;
                }
                let fixed: Vec<(Symbol, Ty)> = self
                    .param_assoc
                    .iter()
                    .filter(|((q, t, a, _), _)| *q == p && *t == trait_id && *a == bound_args)
                    .map(|((_, _, _, n), &ty)| (*n, ty))
                    .collect();
                for (name, want) in fixed {
                    let want = self.t.types.subst(want, params, args);
                    let copy = self.t.traits[trait_id.index()]
                        .assoc
                        .iter()
                        .any(|&(n, c)| n == name && c);
                    let found = self.t.types.intern(TyKind::Assoc {
                        base: arg,
                        trait_index: trait_id.0,
                        args: trait_args.clone().into(),
                        name,
                        copy,
                    });
                    let found = self.resolve_assoc(found);
                    if found != want && !self.t.types.is_wildcard(found) {
                        let message = format!(
                            "`{callee}` needs `{}::{}` to be {}, but it is {}",
                            self.show(arg).trim_matches('`'),
                            self.name(name),
                            self.show(want),
                            self.show(found)
                        );
                        self.error(span, message);
                    }
                }
            }
        }
    }

    /// For a type given to a parameter declared `Copy` that is copyable once the inferable
    /// parameters in it are, records it for the ownership checker, which infers their `Copy`
    /// bounds. Returns whether it did.
    fn copy_inferred(&mut self, ty: Ty, callee: &str, param: Symbol, span: Span) -> bool {
        let inferable: Vec<Ty> = self
            .t
            .types
            .params_in(ty)
            .into_iter()
            .filter(|p| self.t.inferable.contains_key(p))
            .collect();
        if inferable.is_empty() || self.t.types.linearity_assuming(ty, &inferable) != Kind::Copyable
        {
            return false;
        }
        let param = self.name(param).to_string();
        self.t.copy_needs.push(CopyNeed {
            ty,
            span,
            callee: callee.to_string(),
            param,
        });
        true
    }

    /// A trait as written with its arguments: `Oracle<4>`, or `Shape`.
    fn trait_text(&self, trait_id: TraitId, args: &[Ty]) -> String {
        let name = self.name(self.t.traits[trait_id.index()].name);
        if args.is_empty() {
            return name.to_string();
        }
        let args: Vec<String> = args
            .iter()
            .map(|&a| self.t.types.display(a, self.ast).to_string())
            .collect();
        format!("{name}<{}>", args.join(", "))
    }

    /// For `ty`, a generic enum named without arguments (`Maybe::Nothing`), the instance the
    /// surrounding code expects; otherwise `ty`.
    fn instance_expected(&mut self, ty: Ty, expect: Expect, span: Span) -> Ty {
        let Some(s) = self.struct_of(ty) else {
            return ty;
        };
        if !self.struct_params.contains_key(&s) {
            return ty;
        }
        if let Some(want) = expect.ty()
            && let Some(w) = self.struct_of(want)
            && self.t.types.structs[w.index()].template == Some(s)
        {
            return want;
        }
        let params = self.t.types.structs[s.index()].args.clone();
        let args = self.settle(&params, vec![None; params.len()], "variant", span);
        let instance = self.t.types.instantiate(s, args);
        self.t.types.struct_ty(instance)
    }

    /// The generic struct or enum `path` names, if it names one.
    fn generic_struct(&mut self, path: List<Symbol>, span: Span) -> Option<StructId> {
        let (at, rest) = self.qualify(path, span)?;
        let [name] = *rest else { return None };
        let ty = self.path_type(at, name, span)?;
        let TyKind::Struct(id) = *self.t.types.kind(ty) else {
            return None;
        };
        self.struct_params.contains_key(&id).then_some(id)
    }

    /// The `std::<module>` that exports `name`, if it is a non-prelude stdlib item.
    fn std_module(&self, name: Symbol) -> Option<&'static str> {
        let text = self.name(name);
        resolve::std_module_of(text).or(match text {
            "From" => Some("convert"),
            "Iterator" => Some("iter"),
            "Map" | "Set" => Some("collections"),
            "Oracle" | "Ansatz" | "Hamiltonian" | "prepare_ansatz" | "vqe_energy" | "uniform"
            | "qft" | "iqft" | "phase_oracle" | "grover_diffuse" | "grover_search" | "QInt" => {
                Some("quantum")
            }
            "assert_approx" | "assert_complex_approx" | "assert_state_close"
            | "assert_unitary_close" => Some("testing"),
            _ => None,
        })
    }

    /// The help for a standard-library name used without its `use`, if it is one.
    fn std_help(&self, name: Symbol) -> Option<String> {
        let text = self.name(name);
        let module = self.std_module(name)?;
        Some(format!(
            "`{text}` is in `std::{module}`, which the prelude does not import: add \
             `use std::{module}::{text}`"
        ))
    }

    /// A structured `use std::...` insertion at the start of the current module.
    fn std_import_edit(&self, name: Symbol) -> Option<(String, Span)> {
        let text = self.name(name);
        let module = self.std_module(name)?;
        let items = self.ast.list(self.ast.module(self.module).items);
        let pos = items
            .first()
            .map_or(0, |&item| self.ast.item(item).span.start);
        Some((format!("use std::{module}::{text}"), Span::new(pos, pos)))
    }

    /// Help message for Qiskit/Q#-style controlled or adjoint gate names.
    fn quantum_prior_help(text: &str) -> Option<&'static str> {
        match text {
            "cx" | "cnot" => Some("Noev writes controlled gates with `ctrl`: `ctrl a { b.x() }`"),
            "ccx" | "toffoli" => {
                Some("Noev writes doubly-controlled gates with `ctrl`: `ctrl a, b { c.x() }`")
            }
            "cy" => Some("Noev writes controlled gates with `ctrl`: `ctrl a { b.y() }`"),
            "cz" => Some("Noev writes controlled gates with `ctrl`: `ctrl a { b.z() }`"),
            "ch" => Some("Noev writes controlled gates with `ctrl`: `ctrl a { b.h() }`"),
            "cs" => Some("Noev writes controlled gates with `ctrl`: `ctrl a { b.s() }`"),
            "ct" => Some("Noev writes controlled gates with `ctrl`: `ctrl a { b.t() }`"),
            "cp" | "crx" | "cry" | "crz" => {
                Some("Noev writes controlled rotations with `ctrl`: `ctrl a { b.rz(theta) }` (or `p`/`rx`/`ry`)")
            }
            "cswap" | "fredkin" => {
                Some("Noev writes controlled swaps with `ctrl`: `ctrl a { swap(b, c) }`")
            }
            "sdg" => Some("Noev writes inverse gates with `adj`: `adj q.s()`"),
            "tdg" => Some("Noev writes inverse gates with `adj`: `adj q.t()`"),
            _ => None,
        }
    }

    /// The function `name` names in the module `at`, or as written here when `at` is `None`:
    /// the program's, or a standard-library one imported by name. `Err` if the name is
    /// ambiguous, which is reported.
    fn path_fn(
        &mut self,
        at: Option<ModuleId>,
        name: Symbol,
        span: Span,
    ) -> Result<Option<FnRef>, ()> {
        let found = match at {
            None => self.scopes.lexical(self.module, name, Ns::Value),
            Some(module) => self.scopes.qualified(self.module, module, name, Ns::Value),
        };
        let ambiguous = matches!(found, Some(Found::Ambiguous(..)));
        match self.found(found, name, span) {
            Some(Binding::Fn(f)) => Ok(Some(FnRef::Fn(f))),
            Some(Binding::Std(text)) => Ok(Some(FnRef::Std(text))),
            _ if ambiguous => Err(()),
            _ => Ok(None),
        }
    }

    /// The `const` item `name` names in module `at` (or lexically when `at` is `None`).
    fn path_const(&mut self, at: Option<ModuleId>, name: Symbol, span: Span) -> Option<ItemId> {
        let found = match at {
            None => self.scopes.lexical(self.module, name, Ns::Value),
            Some(module) => self.scopes.qualified(self.module, module, name, Ns::Value),
        };
        match self.found(found, name, span) {
            Some(Binding::Const(item)) => Some(item),
            _ => None,
        }
    }

    /// Evaluates a `const` item as a compile-time `i64` (for array sizes and index proofs),
    /// detecting cyclic constant definitions.
    fn eval_const_int(&mut self, item: ItemId) -> Option<i64> {
        if let Some(info) = self.t.consts.get(&item) {
            return info.int_val;
        }
        let ItemKind::Const {
            value, name_span, ..
        } = self.ast.item(item).kind
        else {
            return None;
        };
        if self.resolving_consts.contains(&item) {
            self.error(name_span, "cyclic `const` definition");
            return None;
        }
        self.resolving_consts.push(item);
        let saved_module = self.module;
        self.module = self.scopes.item_module(item);
        let result = self.eval_int_expr(value);
        self.module = saved_module;
        self.resolving_consts.pop();
        result
    }

    fn eval_int_expr(&mut self, id: ExprId) -> Option<i64> {
        let expr = *self.ast.expr(id);
        match expr.kind {
            ExprKind::Int(v) => i64::try_from(v).ok(),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => self.eval_int_expr(operand)?.checked_neg(),
            ExprKind::Binary { op, lhs, rhs } => {
                let a = self.eval_int_expr(lhs)?;
                let b = self.eval_int_expr(rhs)?;
                match op {
                    BinaryOp::Add => a.checked_add(b),
                    BinaryOp::Sub => a.checked_sub(b),
                    BinaryOp::Mul => a.checked_mul(b),
                    BinaryOp::Div if b != 0 => a.checked_div(b),
                    BinaryOp::Rem if b != 0 => a.checked_rem(b),
                    _ => None,
                }
            }
            ExprKind::Name(name) => {
                let item = self.path_const(None, name, expr.span)?;
                self.eval_const_int(item)
            }
            ExprKind::Path(segments) => {
                let (at, rest) = self.qualify(segments, expr.span)?;
                let [name] = *rest else { return None };
                let item = self.path_const(at, name, expr.span)?;
                self.eval_const_int(item)
            }
            _ => None,
        }
    }

    /// What a lookup found, reporting a name that is private or ambiguous.
    fn found(&mut self, found: Option<Found>, name: Symbol, span: Span) -> Option<Binding> {
        match found? {
            Found::Entry(entry) => Some(entry.binding),
            Found::Private(entry) => {
                let message = format!("`{}` is private", self.name(name));
                self.error(span, message);
                Some(entry.binding)
            }
            Found::Ambiguous(a, b) => {
                let message = format!(
                    "`{}` is ambiguous: glob imports bring two different items with that name",
                    self.name(name)
                );
                let labels = &mut self.error(span, message).labels;
                labels.push((a, "one comes from this import".into()));
                labels.push((b, "another from this one".into()));
                None
            }
        }
    }

    /// Whether `name`, written here, names something in `ns`, without reporting anything.
    fn names(&self, name: Symbol, ns: Ns) -> bool {
        matches!(
            self.scopes.lexical(self.module, name, ns),
            Some(Found::Entry(_) | Found::Ambiguous(..))
        )
    }

    /// Splits off the modules a path starts with: the module the rest is in (`None` if the
    /// path does not start with one) and the rest. `None` if the path is broken, which is
    /// reported.
    fn qualify(
        &mut self,
        segments: List<Symbol>,
        span: Span,
    ) -> Option<(Option<ModuleId>, &'a [Symbol])> {
        let path: &'a [Symbol] = self.ast.list(segments);
        if path.len() < 2 {
            return Some((None, path));
        }
        let mut module = match self.scopes.path_start(self.words, self.module, path[0]) {
            None => return Some((None, path)),
            Some(Ok(module)) => module,
            Some(Err(error)) => {
                let message = resolve::path_message(self.ast, path, &error);
                self.error(span, message);
                return None;
            }
        };
        let mut at = 1;
        while at + 1 < path.len() {
            if self.words.is_super(path[at]) {
                let Some(parent) = self.scopes.parent(module) else {
                    let error = PathError::NoParent { at };
                    let message = resolve::path_message(self.ast, path, &error);
                    self.error(span, message);
                    return None;
                };
                module = parent;
            } else {
                match self
                    .scopes
                    .qualified(self.module, module, path[at], Ns::Type)
                {
                    Some(Found::Entry(Entry {
                        binding: Binding::Module(inner),
                        ..
                    })) => module = inner,
                    _ => break,
                }
            }
            at += 1;
        }
        Some((Some(module), &path[at..]))
    }

    /// A path used as a value: a variant such as `Basis::X`, or a constant such as `Float::PI`.
    fn path_value(&mut self, id: ExprId, segments: List<Symbol>, expect: Expect, span: Span) -> Ty {
        let Some((at, rest)) = self.qualify(segments, span) else {
            return Ty::ERROR;
        };
        if let ([name], None) = (rest, at) {
            return self.bare_value(id, *name, expect, span);
        }
        if let ([name], Some(module)) = (rest, at) {
            if let Some(item) = self.path_const(Some(module), *name, span) {
                self.t.res[id.index()] = Res::Const(item);
                return self.t.consts.get(&item).map_or(Ty::ERROR, |c| c.ty);
            }
            let path = self.path_text(segments);
            let message = if !matches!(self.path_fn(Some(module), *name, span), Ok(None)) {
                format!("`{path}` is a function; call it with `{path}(…)`")
            } else if self.path_type(Some(module), *name, span).is_some() {
                format!("`{path}` is a type, not a value")
            } else {
                format!("cannot find the value `{path}`")
            };
            self.error(span, message);
            return Ty::ERROR;
        }
        if let [ty_name, name] = *rest
            && let Some(ty) = self.path_type(at, ty_name, span)
            && let Some(index) = self.variant_index(ty, name)
        {
            let written_self = self.name(ty_name) == "Self";
            let ty = if written_self {
                ty
            } else {
                self.instance_expected(ty, expect, span)
            };
            let TyKind::Struct(s) = *self.t.types.kind(ty) else {
                unreachable!("only enums have variants")
            };
            self.t.res[id.index()] = Res::Variant(s, index);
            let variant = &self.t.types.variants(ty).expect("an enum")[index as usize];
            if !variant.data.is_empty() {
                let path = self.path_text(segments);
                let message = if variant.named {
                    format!("`{path}` holds data; write `{path} {{ … }}`")
                } else {
                    format!("`{path}` holds data; write `{path}(…)`")
                };
                self.error(span, message);
            }
            return ty;
        }
        if let [ty_name, name] = *rest
            && let Some(ty) = self.path_type(at, ty_name, span)
            && let Some(constant) = prelude::constant(ty, self.name(name))
        {
            self.t.res[id.index()] = Res::Builtin(constant);
            return Ty::FLOAT;
        }
        let text = self.path_text(segments);
        let message = format!("cannot find the value `{text}`");
        let first = self.ast.list(segments)[0];
        let help = self.std_help(first);
        let import = self.std_import_edit(first);
        let d = self.error(span, message);
        d.help = help;
        if let Some((use_stmt, insert_span)) = import {
            d.push_suggestion(
                format!("import `{use_stmt}`"),
                Applicability::MachineApplicable,
                insert_span,
                format!("{use_stmt}\n"),
            );
        }
        Ty::ERROR
    }

    /// The index of the variant `name` of `ty`, if `ty` is an enum with one.
    fn variant_index(&self, ty: Ty, name: Symbol) -> Option<u32> {
        let variants = self.t.types.variants(ty)?;
        variants
            .iter()
            .position(|v| v.name == name)
            .map(|i| i as u32)
    }

    fn path_text(&self, segments: List<Symbol>) -> String {
        self.ast
            .list(segments)
            .iter()
            .map(|&s| self.name(s))
            .collect::<Vec<_>>()
            .join("::")
    }

    fn array_expr(&mut self, elems: List<ExprId>, expect: Expect, span: Span) -> Ty {
        let elems = self.ast.list(elems);
        let wanted = expect.ty().and_then(|t| self.t.types.elem_of(t));
        let Some((&first, rest)) = elems.split_first() else {
            return match wanted {
                Some(elem) => self.t.types.array(elem, 0),
                None => {
                    self.error(span, "cannot tell the element type of an empty array")
                        .help =
                        Some("add a type annotation, such as `let a: [Int; 0] = []`".into());
                    Ty::ERROR
                }
            };
        };
        let elem = self.expr(first, wanted.map_or(Expect::None, Expect::Hint));
        for &e in rest {
            self.expr(e, Expect::Ty(elem));
        }
        self.t.types.array(elem, elems.len() as u64)
    }

    fn struct_lit(&mut self, path: ExprId, inits: List<FieldInit>, span: Span) -> Ty {
        let ast = self.ast;
        let path_span = ast.expr(path).span;
        let qualified = match ast.expr(path).kind {
            ExprKind::Path(segments) => Some(self.qualify(segments, path_span)),
            _ => None,
        };
        if let Some(None) = qualified {
            self.skip_inits(inits);
            return Ty::ERROR;
        }
        // `Enum::Variant { … }`: a variant with named fields.
        if let ExprKind::Path(segments) = ast.expr(path).kind
            && let Some(Some((at, &[enum_name, name]))) = qualified
            && let Some(enum_ty) = self.path_type(at, enum_name, path_span)
            && let Some(index) = self.variant_index(enum_ty, name)
        {
            let TyKind::Struct(s) = *self.t.types.kind(enum_ty) else {
                unreachable!("only enums have variants")
            };
            self.t.res[path.index()] = Res::Variant(s, index);
            let variant = self.t.types.variants(enum_ty).expect("an enum")[index as usize].clone();
            if !variant.named {
                let message = if variant.data.is_empty() {
                    format!(
                        "`{}` holds nothing; write it without braces",
                        self.path_text(segments)
                    )
                } else {
                    format!(
                        "`{}` holds values by position; write `{}(…)`",
                        self.path_text(segments),
                        self.path_text(segments)
                    )
                };
                self.error(span, message);
                self.skip_inits(inits);
                return enum_ty;
            }
            let fields: Vec<(Symbol, Ty)> = variant
                .names
                .iter()
                .copied()
                .zip(variant.data.iter().copied())
                .collect();
            self.field_inits(inits, &fields, enum_ty, span);
            return enum_ty;
        }
        let struct_ty = match (ast.expr(path).kind, qualified) {
            (ExprKind::Name(name), _) => self.path_type(None, name, path_span),
            (_, Some(Some((at, &[name])))) => self.path_type(at, name, path_span),
            _ => None,
        };
        let Some(struct_ty) = struct_ty else {
            let span = ast.expr(path).span;
            self.error(span, "cannot find this struct");
            self.skip_inits(inits);
            return Ty::ERROR;
        };
        let Some(id) = self.struct_of(struct_ty) else {
            let message = format!("{} is not a struct", self.show(struct_ty));
            self.error(span, message);
            return Ty::ERROR;
        };
        if self.t.types.structs[id.index()].variants.is_some() {
            let message = format!(
                "{} is an enum; write one of its variants, such as `{}::…`",
                self.show(struct_ty),
                self.t.types.display(struct_ty, ast)
            );
            self.error(span, message);
            self.skip_inits(inits);
            return Ty::ERROR;
        }
        let fields = self.t.types.structs[id.index()].fields.clone();
        // Other modules cannot create a struct whose fields they cannot see.
        for init in ast.list(inits) {
            if let Some(index) = fields.iter().position(|(n, _)| *n == init.name) {
                self.field_visible(id, index, init.span);
            }
        }
        // `Pair { first: 1, second: |0> }`: a generic struct's arguments, from its fields.
        // `Self { … }` is the struct's own type, in its methods.
        let written_self =
            matches!(ast.expr(path).kind, ExprKind::Name(n) if self.name(n) == "Self");
        if self.struct_params.contains_key(&id) && !written_self {
            let params = self.t.types.structs[id.index()].args.clone();
            let found = self.infer(&params, vec![None; params.len()], |this| {
                this.field_inits(inits, &fields, struct_ty, span);
            });
            let args = self.settle(&params, found, "struct literal", path_span);
            let instance = self.t.types.instantiate(id, args);
            return self.t.types.struct_ty(instance);
        }
        self.field_inits(inits, &fields, struct_ty, span);
        struct_ty
    }

    /// Where `vis`, written in the current module, can be used from, reporting a `pub(in …)`
    /// that names no module containing it.
    fn visibility(&mut self, vis: Vis) -> Visible {
        match self.scopes.visibility(self.words, self.module, vis) {
            Ok(visible) => visible,
            Err((span, message)) => {
                self.error(span, message);
                Visible::Within(self.module)
            }
        }
    }

    /// Reports the field `index` of the struct `id` if the current module cannot see it.
    fn field_visible(&mut self, id: StructId, index: usize, span: Span) {
        let id = self.t.types.structs[id.index()].template.unwrap_or(id);
        let Some(&visible) = self.field_vis.get(&id).and_then(|v| v.get(index)) else {
            return;
        };
        if !self.scopes.can_see(self.module, visible) {
            let def = &self.t.types.structs[id.index()];
            let message = format!(
                "the field `{}` of `{}` is private",
                self.name(def.fields[index].0),
                self.name(def.name)
            );
            self.error(span, message);
        }
    }

    /// Reports the method `f` if the current module cannot see it.
    fn method_visible(&mut self, f: FnId, span: Span) {
        let decl = self.ast.function(f);
        let module = self.t.fn_modules[f.index()];
        // Trait methods inherit the visibility of their trait (`spec/modules.md`).
        let vis = match self.t.fn_traits.get(&f) {
            Some(&trait_id) => self.ast.item(self.t.traits[trait_id.index()].item).vis,
            None => decl.vis,
        };
        let visible = self
            .scopes
            .visibility(self.words, module, vis)
            .unwrap_or(Visible::Within(module));
        if !self.scopes.can_see(self.module, visible) {
            let message = format!("`{}` is private", self.name(decl.name));
            self.error(span, message);
        }
    }

    fn skip_inits(&mut self, inits: List<FieldInit>) {
        for init in self.ast.list(inits) {
            if let Some(value) = init.value {
                self.expr(value, Expect::None);
            }
        }
    }

    /// Checks `field: value` (or `field` alone, a variable of that name) against `fields`,
    /// each given exactly once.
    fn field_inits(
        &mut self,
        inits: List<FieldInit>,
        fields: &[(Symbol, Ty)],
        owner: Ty,
        span: Span,
    ) {
        let ast = self.ast;
        let mut seen: Vec<Symbol> = Vec::new();
        for init in ast.list(inits) {
            let Some(&(_, field_ty)) = fields.iter().find(|(n, _)| *n == init.name) else {
                let message = format!(
                    "{} has no field `{}`",
                    self.show(owner),
                    self.name(init.name)
                );
                self.error(init.span, message);
                if let Some(value) = init.value {
                    self.expr(value, Expect::None);
                }
                continue;
            };
            if seen.contains(&init.name) {
                let message = format!("the field `{}` is given twice", self.name(init.name));
                self.error(init.span, message);
            }
            seen.push(init.name);
            let field_ty = self.known(field_ty);
            match init.value {
                Some(value) => {
                    self.expr(value, Expect::Ty(field_ty));
                }
                None => match self.lookup(init.name, init.span) {
                    Some(local) => {
                        let ty = self.t.local(local).ty;
                        let inferred = !self.inference.is_empty() && self.bind_param(field_ty, ty);
                        if ty != field_ty && !inferred && !self.t.types.is_wildcard(ty) {
                            let message = format!(
                                "mismatched types: the field `{}` is {}, but the variable is {}",
                                self.name(init.name),
                                self.show(field_ty),
                                self.show(ty)
                            );
                            self.error(init.span, message);
                        }
                    }
                    None => {
                        let message =
                            format!("cannot find `{}` in this scope", self.name(init.name));
                        self.error(init.span, message);
                    }
                },
            }
        }
        let missing: Vec<&str> = fields
            .iter()
            .filter(|(n, _)| !seen.contains(n))
            .map(|(n, _)| self.name(*n))
            .collect();
        if !missing.is_empty() {
            let message = format!("missing fields: `{}`", missing.join("`, `"));
            self.error(span, message);
        }
    }

    fn condition(&mut self, cond: ExprId) {
        let ty = self.expr(cond, Expect::None);
        let ty = self.t.types.deref(ty);
        if matches!(ty, Ty::BOOL | Ty::BIT) || self.t.types.is_wildcard(ty) {
            return;
        }
        let span = self.ast.expr(cond).span;
        if self.t.types.is_pure_quantum(ty) {
            self.error(span, "a qubit cannot be a condition").help = Some(
                "measure it first (`if <1| mv q { … }`), or use `ctrl` to control on it".into(),
            );
        } else {
            let message = format!(
                "a condition must be `Bool` or `Bit`, but this is {}",
                self.show(ty)
            );
            self.error(span, message);
        }
    }

    fn if_expr(
        &mut self,
        cond: ExprId,
        then: BlockId,
        otherwise: Option<ExprId>,
        expect: Expect,
        span: Span,
    ) -> Ty {
        self.condition(cond);
        // Branches check against what the `if` is expected to be; without an expectation, the
        // `else` branch checks against the `then` branch.
        let then_ty = self.block(then, expect);
        let Some(otherwise) = otherwise else {
            let unit = expect == Expect::Discard
                || then_ty == Ty::UNIT
                || self.t.types.is_wildcard(then_ty);
            if !unit {
                self.error(
                    span,
                    "an `if` without `else` has no value when the condition is false",
                )
                .help = Some("add an `else` branch".into());
                return Ty::ERROR;
            }
            return Ty::UNIT;
        };
        match expect {
            Expect::Discard => {
                let else_ty = self.expr(otherwise, Expect::Discard);
                if then_ty == Ty::NEVER && else_ty == Ty::NEVER {
                    Ty::NEVER
                } else {
                    Ty::UNIT
                }
            }
            Expect::Ty(want) => {
                self.expr(otherwise, Expect::Ty(want));
                want
            }
            Expect::None | Expect::Hint(_) => {
                if then_ty == Ty::NEVER {
                    return self.expr(otherwise, expect);
                }
                let else_expect = if self.t.types.is_wildcard(then_ty) {
                    Expect::None
                } else {
                    Expect::Ty(then_ty)
                };
                let else_ty = self.expr(otherwise, else_expect);
                if self.t.types.is_wildcard(then_ty) {
                    else_ty
                } else {
                    then_ty
                }
            }
        }
    }

    /// `match x { p => a, … }`: each arm's pattern against `x`'s type, the arms' values
    /// combined as an `if`'s branches are, and every value covered.
    fn match_expr(&mut self, scrutinee: ExprId, arms: List<Arm>, expect: Expect, span: Span) -> Ty {
        let ast = self.ast;
        let scrutinee_ty = self.expr(scrutinee, Expect::None);
        let ty = self.t.types.deref(scrutinee_ty);
        // `match mv x` and temporaries give the arms the parts; a place or a reference lends
        // them (`spec/ownership.md` §13).
        let lent = match ast.expr(scrutinee).kind {
            ExprKind::Own {
                kind: OwnKind::Mv, ..
            } => None,
            _ => match *self.t.types.kind(scrutinee_ty) {
                TyKind::Ref { mutable, .. } => Some(mutable),
                _ if self.is_place(scrutinee) => Some(false),
                _ => None,
            },
        };
        let arms = ast.list(arms);
        if arms.is_empty() {
            self.error(span, "a `match` needs at least one arm");
            return Ty::ERROR;
        }
        let mut result: Option<Ty> = None;
        let mut all_never = true;
        for arm in arms {
            let mark = self.scope.len();
            self.lent_bindings = lent;
            self.bind(arm.pat, ty, false);
            self.lent_bindings = None;
            if let Some(guard) = arm.guard {
                self.condition(guard);
            }
            let arm_expect = match expect {
                Expect::Discard | Expect::Ty(_) => expect,
                Expect::None | Expect::Hint(_) => match result {
                    Some(t) if !self.t.types.is_wildcard(t) => Expect::Ty(t),
                    _ => expect,
                },
            };
            let arm_ty = self.expr(arm.body, arm_expect);
            self.scope.truncate(mark);
            if arm_ty != Ty::NEVER {
                all_never = false;
                if result.is_none_or(|t| self.t.types.is_wildcard(t)) {
                    result = Some(arm_ty);
                }
            }
        }
        self.check_exhaustive(ty, arms, span);
        match expect {
            _ if all_never => Ty::NEVER,
            Expect::Discard => Ty::UNIT,
            Expect::Ty(want) => want,
            Expect::None | Expect::Hint(_) => result.unwrap_or(Ty::UNIT),
        }
    }

    /// How many qubits a ket's or bra's computed labels stand for: one for a `Bit` or
    /// `State`, N for an array of them (`spec/types.md` §3). `None` if one was reported.
    fn computed_labels(&mut self, parts: List<KetPart>) -> Option<u64> {
        let mut qubits = Some(0);
        for part in self.ast.list(parts) {
            let KetPart::Value(value) = *part else {
                continue;
            };
            // `{[0, 1]}` is bits, as `{1}` is a bit.
            let hint = match self.ast.expr(value).kind {
                ExprKind::Array(elems) => {
                    let len = self.ast.list(elems).len() as u64;
                    self.t.types.array(Ty::BIT, len)
                }
                _ => Ty::BIT,
            };
            let ty = self.expr(value, Expect::Hint(hint));
            let ty = self.t.types.deref(ty);
            let label = |t: Ty| t == Ty::BIT || Some(t) == self.t.types.state;
            let count = match *self.t.types.kind(ty) {
                _ if label(ty) => Some(1),
                TyKind::Array(elem, len) if label(elem) => Some(len),
                _ if self.t.types.is_wildcard(ty) => None,
                _ => {
                    let message = format!(
                        "a computed label is a `Bit`, `State` or an array of them, not {}",
                        self.show(ty)
                    );
                    let span = self.ast.expr(value).span;
                    self.error(span, message);
                    None
                }
            };
            qubits = qubits.zip(count).map(|(a, b)| a + b);
        }
        qubits
    }

    /// The type a side of an amplitude prepares, if it is a preparation: fixed labels, or a
    /// call to a function that gives a `Qubit` or `[Qubit; N]`.
    fn preparation_type(&mut self, prep: ExprId) -> Option<Ty> {
        let ty = self.expr(prep, Expect::None);
        if self.t.types.is_wildcard(ty) {
            return None;
        }
        let qubits =
            ty == Ty::QUBIT || matches!(*self.t.types.kind(ty), TyKind::Array(Ty::QUBIT, _));
        let shape = match self.ast.expr(prep).kind {
            ExprKind::Ket { .. } => true,
            _ => matches!(self.t.callees[prep.index()], Some(Callee::Fn(_))),
        };
        if qubits && shape {
            return Some(ty);
        }
        let span = self.ast.expr(prep).span;
        self.error(
            span,
            "a preparation is a ket's labels, or a call to a function that prepares a `Qubit` or `[Qubit; N]`",
        );
        None
    }

    /// An integer literal: `value`, or one too large for a `u64`. It is the sized integer or
    /// `Bit` expected, if it fits, and otherwise an `Int`.
    fn int_literal(&mut self, value: Option<u64>, expect: Expect, span: Span) -> Ty {
        let want = expect.ty().map(|t| self.t.types.deref(t));
        if want == Some(Ty::BIT) && value.is_some_and(|v| v <= 1) {
            return Ty::BIT;
        }
        let Some((ty, width)) = want.and_then(|t| Some((t, t.width()?))) else {
            return Ty::INT;
        };
        // After `-`, a signed type's minimum: `-128` as an `i8`.
        let limit = if self.negating {
            -width.min()
        } else {
            width.max()
        };
        if value.is_none_or(|v| i128::from(v) > limit) {
            let message = format!(
                "this literal does not fit in `{}`, which holds {} to {}",
                width.name(),
                width.min(),
                width.max()
            );
            self.error(span, message);
        }
        ty
    }

    /// Whether `id` is a number literal, maybe negated, which takes its type from the other
    /// side of an operator.
    fn is_literal(&self, id: ExprId) -> bool {
        match self.ast.expr(id).kind {
            ExprKind::Int(_) | ExprKind::BigInt | ExprKind::Float(_) | ExprKind::Imag(_) => true,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => self.is_literal(operand),
            _ => false,
        }
    }

    /// Whether `id` names a place: a variable, or a field or element of one.
    fn is_place(&self, id: ExprId) -> bool {
        match self.ast.expr(id).kind {
            ExprKind::Name(_) => matches!(self.t.res[id.index()], Res::Local(_)),
            ExprKind::Field { base, .. }
            | ExprKind::TupleIndex { base, .. }
            | ExprKind::Index { base, .. } => self.is_place(base),
            ExprKind::Own { place, .. } => self.is_place(place),
            _ => false,
        }
    }

    /// Reports the values of `ty` no arm covers.
    fn check_exhaustive(&mut self, ty: Ty, arms: &[Arm], span: Span) {
        let unguarded: Vec<PatId> = arms
            .iter()
            .filter(|a| a.guard.is_none())
            .map(|a| a.pat)
            .collect();
        if self.t.types.is_wildcard(ty) || unguarded.iter().any(|&p| !self.refutable(p)) {
            return;
        }
        let missing = self.uncovered(ty, &unguarded);
        if let [coverage::Witness::Any] = missing.as_slice() {
            let message = format!("this `match` does not cover every {}", self.show(ty));
            self.error(span, message).help = Some("end it with a catch-all arm: `_ => …`".into());
            return;
        }
        if missing.is_empty() {
            return;
        }
        let shown: Vec<String> = missing
            .iter()
            .map(|w| format!("`{}`", self.show_witness(w, ty)))
            .collect();
        let message = format!("this `match` does not cover {}", shown.join(", "));
        self.error(span, message).help =
            Some("add an arm for each, or a catch-all arm: `_ => …`".into());
    }

    fn binary_type(&mut self, op: BinaryOp, lhs: Ty, rhs: Ty, span: Span) -> Ty {
        use BinaryOp::*;
        if self.t.types.is_wildcard(lhs) || self.t.types.is_wildcard(rhs) {
            return match op {
                Or | And | Eq | NotEq | Lt | Le | Gt | Ge => Ty::BOOL,
                _ => Ty::ERROR,
            };
        }
        let result = self.t.types.builtin_binary(op, lhs, rhs);
        if let Some(ty) = result {
            return ty;
        }
        let message = format!(
            "`{}` cannot be applied to {} and {}",
            op.as_str(),
            self.show(lhs),
            self.show(rhs)
        );
        let mixes_complex =
            (lhs.is_complex() && rhs.is_number()) || (lhs.is_number() && rhs.is_complex());
        let help = if matches!((lhs, rhs), (Ty::INT, Ty::FLOAT) | (Ty::FLOAT, Ty::INT)) {
            Some("Noev does not convert between `Int` and `Float` implicitly; use `Float(n)` or a float literal such as `2.0`".to_string())
        } else if mixes_complex {
            let complex = self
                .t
                .types
                .display(if lhs.is_complex() { lhs } else { rhs }, self.ast);
            Some(format!(
                "Noev does not convert to complex numbers implicitly; write `{complex}(x)`"
            ))
        } else if lhs.is_number() && rhs.is_number() {
            Some("Noev does not convert between number types implicitly; convert one side, as in `i64(x)` or `Int(x)`".to_string())
        } else if let Some(index) = op_index(op, false)
            && let name = OPS[index].name
            && let module = OPS[index].module
            && matches!(self.t.types.kind(lhs), TyKind::Struct(_) | TyKind::Param(_))
        {
            Some(format!(
                "to give {} `{}`, implement `std::{module}::{name}` for it",
                self.show(lhs),
                op.as_str()
            ))
        } else {
            None
        };
        self.error(span, message).help = help;
        match op {
            Or | And | Eq | NotEq | Lt | Le | Gt | Ge => Ty::BOOL,
            _ => Ty::ERROR,
        }
    }
}

// Calls.
impl<'a> Checker<'a> {
    /// A call of the program's function `f`, through the path `callee`.
    /// A call of `f`, whose type is `expect`ed to be one, if any: what the arguments leave
    /// unknown of its type arguments, the type expected can tell (`let r: [Qubit; 4] =
    /// fresh()`).
    fn fn_call(
        &mut self,
        id: ExprId,
        callee: ExprId,
        f: FnId,
        args: &[ExprId],
        expect: Expect,
        span: Span,
    ) -> Ty {
        let sig = self.t.fns[f.index()].sig.clone();
        self.t.callees[id.index()] = Some(Callee::Fn(f));
        let generics = self.t.fns[f.index()].generics.clone();
        let given = self.ast.list(self.ast.path_args(callee)).to_vec();
        if generics.is_empty() {
            if !given.is_empty() {
                let span = self.ast.expr(callee).span;
                self.error(span, "this function takes no type arguments");
            }
            return self.check_args(&sig, None, args, span);
        }
        let name = self.name(self.ast.function(f).name).to_string();
        let given = self.given_args(&generics, &given, callee);
        let found = self.infer(&generics, given, |this| {
            this.check_args(&sig, None, args, span);
            if let Some(want) = expect.ty() {
                // A mismatch is reported where the call's type is compared.
                this.bind_param(sig.ret, want);
            }
        });
        let type_args = self.settle(&generics, found, "call", self.ast.expr(callee).span);
        self.check_bounds(&generics, &type_args, &name, span);
        self.check_fn_constraints(f, &generics, &type_args, &name, span);
        let ret = self.t.types.subst(sig.ret, &generics, &type_args);
        let ret = self.resolve_assoc(ret);
        self.t.type_args.insert(id, type_args);
        ret
    }

    /// The type arguments written with `::<…>` on `callee`, for `generics`, each `None` if
    /// none is written.
    fn given_args(&mut self, generics: &[Ty], given: &[TypeId], callee: ExprId) -> Vec<Option<Ty>> {
        if given.is_empty() {
            return vec![None; generics.len()];
        }
        if given.len() != generics.len() {
            let span = self.ast.expr(callee).span;
            let message = format!(
                "this takes {} type argument{}, but {} {} given",
                generics.len(),
                if generics.len() == 1 { "" } else { "s" },
                given.len(),
                if given.len() == 1 { "was" } else { "were" }
            );
            self.error(span, message);
        }
        let span = self.ast.expr(callee).span;
        let mut args: Vec<Option<Ty>> = Vec::new();
        for (i, &t) in given.iter().enumerate() {
            let arg = self.resolve_type_arg(t);
            // One of the wrong kind is reported, and the argument inferred instead.
            let fits = generics
                .get(i)
                .is_none_or(|&p| self.check_arg_kinds(&[p], &[arg], span));
            args.push(fits.then_some(arg));
        }
        args.resize(generics.len(), None);
        args
    }

    /// A call of the built-in function or conversion named `text`, if there is one.
    fn builtin_call(&mut self, id: ExprId, text: &str, args: &[ExprId], span: Span) -> Option<Ty> {
        if let Some(target) = prelude::builtin_type(text) {
            return Some(self.conversion(id, target, args, span));
        }
        Some(match text {
            "print" | "eprint" => self.print_call(id, text == "eprint", args),
            "qasm" => self.qasm_call(id, args, span),
            "measure" => self.measure_fn(id, args, span),
            "measure_reset" => self.measure_reset_fn(id, args, span),
            "amplitudes" => self.amplitudes_fn(id, args, span),
            "fft" | "ifft" => self.fourier_fn(id, text == "ifft", args, span),
            "stdout" | "stderr" | "stdin" | "var" | "args" | "current_dir" | "read_to_string"
            | "read" | "write" | "write_bytes" | "exists" | "create_dir_all" | "remove_file" => {
                self.std_free_call(id, text, args, span)
            }
            _ => {
                let (builtin, sig) = prelude::function(&mut self.t.types, text)?;
                self.t.callees[id.index()] = Some(Callee::Builtin(builtin));
                self.check_args(&sig, None, args, span)
            }
        })
    }

    /// A call of a function named by one name, `name`, through `callee`.
    fn name_call(
        &mut self,
        id: ExprId,
        callee: ExprId,
        name: Symbol,
        args: &[ExprId],
        expect: Expect,
        span: Span,
    ) -> Ty {
        let callee_expr = *self.ast.expr(callee);
        if let Some(local) = self.lookup(name, callee_expr.span) {
            self.t.res[callee.index()] = Res::Local(local);
            let local_ty = self.t.local(local).ty;
            self.t.expr_types[callee.index()] = local_ty;
            if let TyKind::ExternCFn { params, ret } = self.t.types.kind(local_ty).clone() {
                let sig = Sig {
                    receiver: None,
                    params: params.into_vec(),
                    ret,
                    is_unsafe: true,
                    reversible: Reversible::No,
                };
                self.t.callees[id.index()] = Some(Callee::FnPtr);
                return self.check_args(&sig, None, args, span);
            }
            if let Some(ret) = self.call_fn_value(id, local_ty, args, span) {
                return ret;
            }
            let message = format!("`{}` is a variable, not a function", self.name(name));
            self.error(callee_expr.span, message);
            return self.skip_args(args);
        }
        let Ok(found) = self.path_fn(None, name, callee_expr.span) else {
            return self.skip_args(args);
        };
        match found {
            Some(FnRef::Fn(f)) => return self.fn_call(id, callee, f, args, expect, span),
            Some(FnRef::Std(text)) => {
                if let Some(ty) = self.builtin_call(id, text, args, span) {
                    return ty;
                }
            }
            None => {}
        }
        let text = self.name(name).to_string();
        if let Some(help) = self.std_help(name) {
            let import = self.std_import_edit(name);
            let message = format!("cannot find the function `{text}`");
            let d = self.error(callee_expr.span, message);
            d.help = Some(help);
            if let Some((use_stmt, insert_span)) = import {
                d.push_suggestion(
                    format!("import `{use_stmt}`"),
                    Applicability::MachineApplicable,
                    insert_span,
                    format!("{use_stmt}\n"),
                );
            }
            return self.skip_args(args);
        }
        if text == "split" {
            return self.split_fn(id, callee, args, expect, span);
        }
        if text == "concat" {
            return self.concat_fn(id, None, args, span);
        }
        if let Some(ty) = self.builtin_call(id, &text, args, span) {
            return ty;
        }
        if let Some(ty) = self.try_type_call(id, callee, None, name, args, expect, span) {
            return ty;
        }
        let message = if self.names(name, Ns::Type) {
            format!("`{text}` is a struct; create one with `{text} {{ … }}`")
        } else {
            format!("cannot find the function `{text}`")
        };
        let prior_help = Self::quantum_prior_help(&text);
        let d = self.error(callee_expr.span, message);
        if let Some(help) = prior_help {
            d.help = Some(help.to_string());
        }
        self.skip_args(args)
    }

    /// Resolves a type called as a conversion `Target(x)` (including aliases to built-in
    /// types and any type implementing `std::convert::From`, `spec/types.md` §4).
    #[allow(clippy::too_many_arguments)]
    fn try_type_call(
        &mut self,
        id: ExprId,
        callee: ExprId,
        at: Option<ModuleId>,
        name: Symbol,
        args: &[ExprId],
        expect: Expect,
        span: Span,
    ) -> Option<Ty> {
        let callee_span = self.ast.expr(callee).span;
        let target = self.path_type(at, name, callee_span)?;
        let target = self.instantiate_target(target, callee, expect, callee_span);
        if self.t.types.is_builtin_convertible(target) {
            return Some(self.conversion(id, target, args, span));
        }
        let from_id = self.t.types.from_trait?;
        if !self.implements(target, TraitId(from_id), None) {
            return None;
        }
        let from_fn = self.t.traits[from_id as usize].fns[0];
        let sig = self.t.fns[from_fn.index()].sig.clone();
        self.t.callees[id.index()] = Some(Callee::Fn(from_fn));
        Some(self.method_args(id, from_fn, &sig, Some(target), None, args, span))
    }

    /// Instantiates a generic struct/enum `target` for `Target::<A>(x)` or `Target::from(x)`
    /// from explicit turbofish arguments or `expect`.
    fn instantiate_target(&mut self, target: Ty, callee: ExprId, expect: Expect, span: Span) -> Ty {
        let Some(s) = self.struct_of(target) else {
            return target;
        };
        if !self.struct_params.contains_key(&s) {
            return target;
        }
        let given = self.ast.list(self.ast.path_args(callee)).to_vec();
        if !given.is_empty() {
            let params = self.t.types.structs[s.index()].args.clone();
            if given.len() != params.len() {
                let message = format!(
                    "this takes {} type argument{}, but {} {} given",
                    params.len(),
                    if params.len() == 1 { "" } else { "s" },
                    given.len(),
                    if given.len() == 1 { "was" } else { "were" }
                );
                self.error(span, message);
                return target;
            }
            let resolved: Vec<Ty> = given.iter().map(|&t| self.resolve_type_arg(t)).collect();
            if self.check_arg_kinds(&params, &resolved, span) {
                let instance = self.t.types.instantiate(s, resolved);
                return self.t.types.struct_ty(instance);
            }
            return target;
        }
        if let Some(want) = expect.ty()
            && let Some(w) = self.struct_of(self.t.types.deref(want))
            && self.t.types.structs[w.index()].template == Some(s)
        {
            return self.t.types.deref(want);
        }
        target
    }

    fn call(
        &mut self,
        id: ExprId,
        callee: ExprId,
        args: List<ExprId>,
        expect: Expect,
        span: Span,
    ) -> Ty {
        let ast = self.ast;
        let callee_expr = *ast.expr(callee);
        let args = ast.list(args);
        match callee_expr.kind {
            ExprKind::Name(name) => self.name_call(id, callee, name, args, expect, span),
            ExprKind::Path(segments) => {
                let path_span = callee_expr.span;
                let Some((at, rest)) = self.qualify(segments, path_span) else {
                    return self.skip_args(args);
                };
                if let ([name], None) = (rest, at) {
                    // `swap::<Int>`: a path only for its arguments.
                    if !BARE_VARIANTS.contains(&self.name(*name)) {
                        return self.name_call(id, callee, *name, args, expect, span);
                    }
                    return self.bare_call(id, *name, args, expect, span);
                }
                if let ([name], Some(module)) = (rest, at) {
                    let Ok(found) = self.path_fn(Some(module), *name, path_span) else {
                        return self.skip_args(args);
                    };
                    match found {
                        Some(FnRef::Fn(f)) => {
                            return self.fn_call(id, callee, f, args, expect, span);
                        }
                        Some(FnRef::Std(text)) => {
                            if let Some(ty) = self.builtin_call(id, text, args, span) {
                                return ty;
                            }
                        }
                        None => {}
                    }
                    if let Some(ty) =
                        self.try_type_call(id, callee, Some(module), *name, args, expect, span)
                    {
                        return ty;
                    }
                    let message =
                        format!("cannot find the function `{}`", self.path_text(segments));
                    self.error(path_span, message);
                    return self.skip_args(args);
                }
                if let [ty_name, name] = *rest
                    && let Some(ty) = self.path_type(at, ty_name, path_span)
                    && let Some(index) = self.variant_index(ty, name)
                {
                    let path = self.path_text(segments);
                    return self.variant_call(id, ty, index, &path, args, span);
                }
                // `Trait::f(x, …)`: the trait's function, for the type of its receiver.
                if let [trait_name, name] = *rest
                    && let Some(trait_id) = self.trait_at(at, trait_name)
                {
                    let ast = self.ast;
                    let Some(&f) = self.t.traits[trait_id.index()]
                        .fns
                        .iter()
                        .find(|&&f| ast.function(f).name == name)
                    else {
                        let message = format!(
                            "`{}` has no function `{}`",
                            self.name(trait_name),
                            self.name(name)
                        );
                        self.error(path_span, message);
                        return self.skip_args(args);
                    };
                    let sig = self.t.fns[f.index()].sig.clone();
                    let self_param = self.t.traits[trait_id.index()].self_param;
                    let receiver = sig.receiver.map(|kind| match kind {
                        OwnKind::Mv => self_param,
                        OwnKind::Ref => self.t.types.reference(false, self_param),
                        OwnKind::Mut => self.t.types.reference(true, self_param),
                    });
                    self.t.callees[id.index()] = Some(Callee::Fn(f));
                    return self.method_args(id, f, &sig, None, receiver, args, span);
                }
                if let [ty_name, name] = *rest
                    && at.is_none()
                    && self.name(ty_name) == "Vec"
                    && matches!(self.name(name), "new" | "with_capacity")
                {
                    return self.vec_ctor_call(
                        id,
                        callee,
                        self.name(name) == "with_capacity",
                        args,
                        expect,
                        span,
                    );
                }
                if let [ty_name, name] = *rest
                    && let Some(target) = self.path_type(at, ty_name, path_span)
                    && self.t.types.is_builtin_convertible(target)
                    && self.name(name) == "from"
                {
                    return self.conversion(id, target, args, span);
                }
                if let [ty_name, name] = *rest
                    && let Some(target) = self.path_type(at, ty_name, path_span)
                    && target.width().is_some()
                    && self.name(name) == "try_from"
                {
                    return self.try_conversion(id, target, args, span);
                }
                if let [ty_name, name] = *rest
                    && let Some(ty) = self.path_type(at, ty_name, path_span)
                {
                    let ty = self.instantiate_target(ty, callee, expect, path_span);
                    if let Some((callee_kind, sig)) = self.lookup_method(ty, name, path_span) {
                        if let Callee::Fn(f) = callee_kind {
                            self.method_visible(f, path_span);
                        }
                        self.t.callees[id.index()] = Some(callee_kind);
                        // `Type::method(x, …)` passes the receiver as the first argument.
                        let receiver = sig.receiver.map(|kind| match kind {
                            OwnKind::Mv => ty,
                            OwnKind::Ref => self.t.types.reference(false, ty),
                            OwnKind::Mut => self.t.types.reference(true, ty),
                        });
                        return match callee_kind {
                            Callee::Fn(f) => {
                                self.method_args(id, f, &sig, Some(ty), receiver, args, span)
                            }
                            _ => self.check_args(&sig, receiver, args, span),
                        };
                    }
                    let message =
                        format!("{} has no function `{}`", self.show(ty), self.name(name));
                    self.error(callee_expr.span, message);
                    return self.skip_args(args);
                }
                let message = format!("cannot find the function `{}`", self.path_text(segments));
                self.error(callee_expr.span, message);
                self.skip_args(args)
            }
            _ => {
                let ty = self.expr(callee, Expect::None);
                if let TyKind::ExternCFn { params, ret } = self.t.types.kind(ty).clone() {
                    let sig = Sig {
                        receiver: None,
                        params: params.into_vec(),
                        ret,
                        is_unsafe: true,
                        reversible: Reversible::No,
                    };
                    self.t.callees[id.index()] = Some(Callee::FnPtr);
                    return self.check_args(&sig, None, args, span);
                }
                if let Some(ret) = self.call_fn_value(id, ty, args, span) {
                    return ret;
                }
                self.error(callee_expr.span, "only functions can be called");
                self.skip_args(args)
            }
        }
    }

    /// `Enum::Variant(values…)`: like a call to a function taking the variant's data.
    fn variant_call(
        &mut self,
        id: ExprId,
        enum_ty: Ty,
        index: u32,
        path: &str,
        args: &[ExprId],
        span: Span,
    ) -> Ty {
        let TyKind::Struct(s) = *self.t.types.kind(enum_ty) else {
            unreachable!("only enums have variants")
        };
        let variant = self.t.types.variants(enum_ty).expect("an enum")[index as usize].clone();
        if variant.named || variant.data.is_empty() {
            let message = if variant.named {
                format!("`{path}` has named fields; write `{path} {{ … }}`")
            } else {
                format!("`{path}` holds nothing; write it without `(…)`")
            };
            self.error(span, message);
            self.skip_args(args);
            return enum_ty;
        }
        let sig = Sig {
            receiver: None,
            params: variant.data.clone(),
            ret: enum_ty,
            is_unsafe: false,
            reversible: Reversible::Yes,
        };
        // `Maybe::Just(x)`: a generic enum's arguments, from the variant's data. `Self::Just(x)`
        // is the enum's own type, in its methods.
        if self.struct_params.contains_key(&s) && !path.starts_with("Self::") {
            let params = self.t.types.structs[s.index()].args.clone();
            let found = self.infer(&params, vec![None; params.len()], |this| {
                this.check_args(&sig, None, args, span);
            });
            let type_args = self.settle(&params, found, "variant", span);
            let instance = self.t.types.instantiate(s, type_args);
            self.t.callees[id.index()] = Some(Callee::Variant(instance, index));
            return self.t.types.struct_ty(instance);
        }
        self.t.callees[id.index()] = Some(Callee::Variant(s, index));
        self.check_args(&sig, None, args, span);
        enum_ty
    }

    /// The standard library's `Option<T>` (one type argument) or `Result<T, E>` (two): an enum
    /// made the first time each is used (`spec/types.md` §2).
    fn std_enum(&mut self, args: Vec<Ty>) -> Ty {
        let template = self.std_template(args.len() == 2);
        let id = self.t.types.instantiate(template, args);
        self.t.types.struct_ty(id)
    }

    /// The generic definition of `Option<T>`, or of `Result<T, E>` if `result`, made the
    /// first time it is needed.
    fn std_template(&mut self, result: bool) -> StructId {
        let ast = self.ast;
        let symbol = |text: &str| ast.symbols.get(text).expect("interned by the parser");
        let name = symbol(if result { "Result" } else { "Option" });
        if let Some(&id) = self.std_enums.get(&name) {
            return id;
        }
        let variant = |text: &str, data: Vec<Ty>| VariantDef {
            name: symbol(text),
            span: Span::default(),
            data,
            names: Vec::new(),
            named: false,
        };
        // The parameters are only ever shown replaced, so they can share the enum's name.
        let value = self.t.types.param(name, false);
        let (args, variants) = if result {
            let error = self.t.types.param(name, false);
            (
                vec![value, error],
                vec![variant("Ok", vec![value]), variant("Err", vec![error])],
            )
        } else {
            (
                vec![value],
                vec![variant("Some", vec![value]), variant("None", Vec::new())],
            )
        };
        let id = StructId(self.t.types.structs.len() as u32);
        self.t.types.structs.push(StructDef {
            name,
            span: Span::default(),
            fields: Vec::new(),
            variants: Some(variants),
            args,
            bare: true,
            template: None,
            is_extern_c: false,
        });
        self.std_enums.insert(name, id);
        id
    }

    /// The `Option` or `Result` that `expect` asks for, if it has the variant `name`, and the
    /// variant's index.
    fn expected_variant(&self, name: Symbol, expect: Expect) -> Option<(Ty, u32)> {
        let ty = self.t.types.deref(expect.ty()?);
        let TyKind::Struct(s) = *self.t.types.kind(ty) else {
            return None;
        };
        if !self.t.types.structs[s.index()].bare {
            return None;
        }
        Some((ty, self.variant_index(ty, name)?))
    }

    /// The enum `Some`, `None`, `Ok` or `Err` belongs to.
    fn bare_owner(&self, name: Symbol) -> &'static str {
        if matches!(self.name(name), "Some" | "None") {
            "Option"
        } else {
            "Result"
        }
    }

    /// Reports a bare variant whose enum cannot be told from what is expected.
    fn unknown_bare(&mut self, name: Symbol, expect: Expect, span: Span) -> Ty {
        let text = self.name(name).to_string();
        let owner = self.bare_owner(name);
        match expect.ty() {
            Some(want) if self.t.types.is_wildcard(want) => {}
            Some(want) => {
                let message = format!(
                    "mismatched types: expected {}, found `{text}`, a variant of `{owner}`",
                    self.show(want)
                );
                self.error(span, message);
            }
            None => {
                let example = match text.as_str() {
                    "None" => "let x: Option<Int> = None",
                    "Ok" => "let r: Result<Int, String> = Ok(1)",
                    _ => "let r: Result<Int, String> = Err(\"failed\")",
                };
                let message = format!("cannot tell which `{owner}` `{text}` is");
                self.error(span, message).help = Some(format!("write its type, as in `{example}`"));
            }
        }
        Ty::ERROR
    }

    /// `None`, of the `Option` expected.
    fn bare_value(&mut self, id: ExprId, name: Symbol, expect: Expect, span: Span) -> Ty {
        let text = self.name(name).to_string();
        if text != "None" {
            self.error(span, format!("`{text}` holds data; write `{text}(…)`"));
            return Ty::ERROR;
        }
        let Some((ty, index)) = self.expected_variant(name, expect) else {
            return self.unknown_bare(name, expect, span);
        };
        let TyKind::Struct(s) = *self.t.types.kind(ty) else {
            unreachable!("only enums have variants")
        };
        self.t.res[id.index()] = Res::Variant(s, index);
        ty
    }

    /// `Some(x)`, `Ok(x)` or `Err(e)`, of the enum expected; without one, `Some(x)` is the
    /// `Option` of `x`'s type.
    fn bare_call(
        &mut self,
        id: ExprId,
        name: Symbol,
        args: &[ExprId],
        expect: Expect,
        span: Span,
    ) -> Ty {
        let text = self.name(name).to_string();
        if let Some((ty, index)) = self.expected_variant(name, expect) {
            return self.variant_call(id, ty, index, &text, args, span);
        }
        if text != "Some" {
            self.skip_args(args);
            return self.unknown_bare(name, expect, span);
        }
        let [arg] = *args else {
            self.error(span, "`Some(…)` holds one value");
            return self.skip_args(args);
        };
        let found = self.expr(arg, Expect::None);
        if self.t.types.is_wildcard(found) {
            return Ty::ERROR;
        }
        // A reference to a copyable value holds a copy, as when it is passed by value.
        let value = match *self.t.types.kind(found) {
            TyKind::Ref { inner, .. } if self.t.types.linearity(inner) == Kind::Copyable => {
                self.coerce(arg, found, inner);
                inner
            }
            _ => found,
        };
        let ty = self.std_enum(vec![value]);
        let TyKind::Struct(s) = *self.t.types.kind(ty) else {
            unreachable!("`Option` is an enum")
        };
        self.t.callees[id.index()] = Some(Callee::Variant(s, 0));
        ty
    }

    /// A method or associated function of `ty`, built-in or declared in a struct.
    fn lookup_method(&mut self, ty: Ty, name: Symbol, span: Span) -> Option<(Callee, Sig)> {
        if let Some(id) = self.struct_of(ty) {
            // An instance's methods are its generic definition's.
            let id = self.t.types.structs[id.index()].template.unwrap_or(id);
            if let Some(&f) = self.methods.get(&(id, name)) {
                return Some((Callee::Fn(f), self.t.fns[f.index()].sig.clone()));
            }
        }
        let text = self.ast.name(name);
        if let Some((builtin, sig)) = prelude::method(&mut self.t.types, ty, text) {
            return Some((Callee::Builtin(builtin), sig));
        }
        if let Some((op, sig)) = self.std_method(ty, text) {
            return Some((Callee::Builtin(Builtin::Std(op)), sig));
        }
        // A trait's function, for a type that implements the trait.
        let f = self.trait_fn(ty, name, span)?;
        Some((Callee::Fn(f), self.t.fns[f.index()].sig.clone()))
    }

    /// The function `name` of a trait `ty` implements, reporting when several have one.
    fn trait_fn(&mut self, ty: Ty, name: Symbol, span: Span) -> Option<FnId> {
        let ast = self.ast;
        let candidates: Vec<FnId> = (0..self.t.traits.len())
            .filter(|&t| self.implements(ty, TraitId(t as u32), None))
            .filter_map(|t| {
                self.t.traits[t]
                    .fns
                    .iter()
                    .copied()
                    .find(|&f| ast.function(f).name == name)
            })
            .collect();
        if candidates.is_empty() && self.t.inferable.contains_key(&ty) {
            return self.inferred_trait_fn(ty, name, span);
        }
        if candidates.len() > 1 {
            let traits: Vec<String> = candidates
                .iter()
                .map(|f| {
                    format!(
                        "`{}`",
                        self.name(self.t.traits[self.t.fn_traits[f].index()].name)
                    )
                })
                .collect();
            let first = self.name(self.t.traits[self.t.fn_traits[&candidates[0]].index()].name);
            let message = format!(
                "`{}` is a function of {}, which {} implements",
                self.name(name),
                traits.join(" and "),
                self.show(ty)
            );
            let help = format!("say which with `{first}::{}(…)`", self.name(name));
            self.error(span, message).help = Some(help);
        }
        candidates.first().copied()
    }

    /// For `x.f()` on an inferable parameter `T`, the function `f` of the one trait without
    /// parameters that has one, recording that `T` needs that trait.
    fn inferred_trait_fn(&mut self, ty: Ty, name: Symbol, span: Span) -> Option<FnId> {
        let ast = self.ast;
        let candidates: Vec<(TraitId, FnId)> = self
            .t
            .traits
            .iter()
            .enumerate()
            .filter(|(_, t)| t.params.is_empty())
            .filter_map(|(i, t)| {
                let f = t
                    .fns
                    .iter()
                    .copied()
                    .find(|&f| ast.function(f).name == name)?;
                Some((TraitId(i as u32), f))
            })
            .collect();
        match *candidates.as_slice() {
            [] => None,
            [(trait_id, f)] => {
                self.infer_bound(ty, trait_id, span);
                Some(f)
            }
            [(first, first_fn), ..] => {
                let traits: Vec<String> = candidates
                    .iter()
                    .map(|&(t, _)| format!("`{}`", self.name(self.t.traits[t.index()].name)))
                    .collect();
                let param = self.t.types.display(ty, ast).to_string();
                let message = format!(
                    "`{}` is a function of {}, so `{param}` needs a bound saying which",
                    self.name(name),
                    traits.join(" and "),
                );
                let help = format!(
                    "write `{param}: {}`, or another of them",
                    self.name(self.t.traits[first.index()].name)
                );
                self.error(span, message).help = Some(help);
                // Reported: carry on with the first, so nothing else is.
                self.infer_bound(ty, first, span);
                Some(first_fn)
            }
        }
    }

    /// Records that the inferable parameter `ty` needs `trait_id`, here, if it does not
    /// already. Returns whether `ty` is inferable.
    fn infer_bound(&mut self, ty: Ty, trait_id: TraitId, span: Span) -> bool {
        if !self.t.inferable.contains_key(&ty) || !self.t.traits[trait_id.index()].params.is_empty()
        {
            return false;
        }
        let needs = self.inferred.entry(ty).or_default();
        if !needs.iter().any(|&(t, _)| t == trait_id) {
            needs.push((trait_id, span));
        }
        true
    }

    /// After every body: the trait bounds inferred for each parameter, followed through the
    /// calls that pass it on, and checked at each call that gives a type (`spec/types.md`
    /// §6).
    fn check_inferred_bounds(&mut self) {
        if self.inferred.is_empty() {
            return;
        }
        let mut calls: Vec<(ExprId, FnId, Vec<Ty>)> = self
            .t
            .type_args
            .iter()
            .filter_map(|(&e, args)| match self.t.callees[e.index()] {
                Some(Callee::Fn(g)) => Some((e, g, args.clone())),
                _ => None,
            })
            .collect();
        calls.sort_by_key(|c| c.0.index());
        // A parameter passed on to one that needs a trait needs it too, through any number
        // of calls: each call is an edge from the callee's parameter to the caller's.
        let mut edges: FxHashMap<Ty, Vec<(Ty, Span)>> = FxHashMap::default();
        for (e, g, args) in &calls {
            for (&p, &arg) in self.t.fns[g.index()].generics.iter().zip(args) {
                if arg != p && self.t.inferable.contains_key(&arg) {
                    edges
                        .entry(p)
                        .or_default()
                        .push((arg, self.ast.expr(*e).span));
                }
            }
        }
        let mut work: Vec<(Ty, TraitId)> = self
            .inferred
            .iter()
            .flat_map(|(&p, needs)| needs.iter().map(move |&(t, _)| (p, t)))
            .collect();
        while let Some((p, t)) = work.pop() {
            for &(arg, span) in edges.get(&p).into_iter().flatten() {
                if !self.implements(arg, t, Some(&[])) {
                    self.infer_bound(arg, t, span);
                    work.push((arg, t));
                }
            }
        }
        for (e, g, args) in &calls {
            let span = self.ast.expr(*e).span;
            let generics = self.t.fns[g.index()].generics.clone();
            for (&p, &arg) in generics.iter().zip(args) {
                if self.t.inferable.contains_key(&arg) || self.t.types.is_wildcard(arg) {
                    continue;
                }
                let needs = self.inferred.get(&p).cloned().unwrap_or_default();
                for (t, at) in needs {
                    if self.implements(arg, t, Some(&[])) {
                        continue;
                    }
                    let trait_name = self.name(self.t.traits[t.index()].name).to_string();
                    let param = self.t.types.display(p, self.ast).to_string();
                    let message = format!(
                        "`{}` needs `{param}: {trait_name}`, but {} does not implement `{trait_name}`",
                        self.name(self.ast.function(*g).name),
                        self.show(arg)
                    );
                    self.error(span, message)
                        .labels
                        .push((at, format!("`{param}: {trait_name}` is needed here")));
                }
            }
        }
    }

    /// An operator on a type of the program's own, a call of the operator's trait's function
    /// (`fn_index`, `0` for single-method traits) with `receiver` as receiver: trait `index`
    /// in [`OPS`] (`std::ops` or `std::cmp`). `None` for a built-in type, for a comparable
    /// enum without its own `impl Eq`, or when the trait's module is not used, leaving the
    /// operator built in.
    #[allow(clippy::too_many_arguments)]
    fn operator(
        &mut self,
        id: ExprId,
        index: usize,
        fn_index: usize,
        word: &'static str,
        receiver: ExprId,
        receiver_ty: Ty,
        args: &[ExprId],
        span: Span,
    ) -> Option<Ty> {
        let trait_id = TraitId(self.t.types.ops[index]?);
        let base = self.t.types.deref(receiver_ty);
        if !matches!(
            self.t.types.kind(base),
            TyKind::Struct(_) | TyKind::Param(_)
        ) {
            return None;
        }
        // Comparable enums (`Option<Int>`, plain enums) keep built-in `==`/`!=` unless they
        // explicitly implement `Eq`.
        if OPS[index].kind == OpKind::Eq
            && self.t.types.is_comparable(base)
            && !self
                .t
                .impls
                .iter()
                .any(|i| i.trait_id == trait_id && i.matches(&self.t.types, base, None).is_some())
        {
            return None;
        }
        let trait_name = self.name(self.t.traits[trait_id.index()].name).to_string();
        if !self.implements(base, trait_id, None) {
            let message = format!(
                "`{word}` cannot be applied to {}: it does not implement `{trait_name}`",
                self.show(base)
            );
            let help = if self.t.types.as_param(base).is_some() {
                format!(
                    "bound it: `{}: {trait_name}`",
                    self.show(base).trim_matches('`')
                )
            } else {
                format!(
                    "implement `std::{}::{trait_name}` for it",
                    OPS[index].module
                )
            };
            self.error(span, message).help = Some(help);
            return Some(self.skip_args(args));
        }
        let f = self.t.traits[trait_id.index()].fns[fn_index];
        let sig = self.t.fns[f.index()].sig.clone();
        self.t.callees[id.index()] = Some(Callee::Fn(f));
        self.t.receivers[id.index()] = sig.receiver;
        if base != receiver_ty {
            self.t.adjust[receiver.index()] = Adjust::Deref;
        }
        let errors = self.diagnostics.len();
        let outer = self.operator.replace((word, span));
        let ty = self.method_args(id, f, &sig, Some(base), None, args, span);
        self.operator = outer;
        // A side that does not fit leaves `Output` unknown: one error is enough.
        Some(if self.diagnostics.len() > errors {
            Ty::ERROR
        } else {
            ty
        })
    }

    fn method_call(
        &mut self,
        id: ExprId,
        receiver: ExprId,
        method: Symbol,
        args: List<ExprId>,
        span: Span,
    ) -> Ty {
        let args = self.ast.list(args);
        let receiver_ty = self.expr(receiver, Expect::None);
        let base = self.t.types.deref(receiver_ty);
        if self.t.types.is_wildcard(base) {
            return self.skip_args(args);
        }
        if self.name(method) == "concat"
            && matches!(
                self.t.types.kind(base),
                TyKind::Array(..) | TyKind::SizedArray(..)
            )
        {
            return self.concat_fn(id, Some((receiver, base)), args, span);
        }
        let Some((callee, sig)) = self.lookup_method(base, method, span) else {
            let mname = self.name(method).to_string();
            let message = format!("{} has no method `{mname}`", self.show(base));
            let prior_help = if base == Ty::QUBIT {
                Self::quantum_prior_help(&mname)
            } else if mname == "discard"
                && matches!(
                    self.t.types.kind(base),
                    TyKind::Array(elem, _) | TyKind::SizedArray(elem, _) if *elem == Ty::QUBIT
                )
            {
                Some("`discard()` is defined on a single `Qubit`; to consume a `[Qubit; N]` register, use `let _ = mv r.measure()`")
            } else if mname == "prob" && matches!(self.t.types.kind(base), TyKind::Distribution(_))
            {
                Some("use `.probability(v)` on `Distribution<T>`")
            } else {
                None
            };
            let d = self.error(span, message);
            if let Some(help) = prior_help {
                d.help = Some(help.to_string());
            }
            return self.skip_args(args);
        };
        if let Callee::Fn(f) = callee {
            self.method_visible(f, span);
        }
        if sig.receiver.is_none() {
            let message = format!(
                "`{0}` is an associated function, not a method; call it as `{1}::{0}(…)`",
                self.name(method),
                self.t.types.display(base, self.ast)
            );
            self.error(span, message);
            return self.skip_args(args);
        }
        self.t.callees[id.index()] = Some(callee);
        self.t.receivers[id.index()] = sig.receiver;
        if base != receiver_ty {
            self.t.adjust[receiver.index()] = Adjust::Deref;
        }
        match callee {
            Callee::Fn(f) => self.method_args(id, f, &sig, Some(base), None, args, span),
            _ => self.check_args(&sig, None, args, span),
        }
    }

    /// The arguments of a call `id` of the method or associated function `f` of `owner`'s
    /// type, and the call's type. For a generic struct's method, `owner`'s type arguments
    /// are the struct's; the method's own are inferred. `owner` is `None` for `Trait::f(…)`.
    #[allow(clippy::too_many_arguments)]
    fn method_args(
        &mut self,
        id: ExprId,
        f: FnId,
        sig: &Sig,
        owner: Option<Ty>,
        receiver: Option<Ty>,
        args: &[ExprId],
        span: Span,
    ) -> Ty {
        let generics = self.t.fns[f.index()].generics.clone();
        if generics.is_empty() {
            return self.check_args(sig, receiver, args, span);
        }
        // The struct's arguments, when `owner` is an instance rather than its definition;
        // for a trait's function, `Self` is `owner`.
        let mut known = vec![None; generics.len()];
        if let Some(&trait_id) = self.t.fn_traits.get(&f) {
            // `Trait::f(x)` names no type: `Self` is inferred from `x`.
            known[0] = owner;
            // A `Self` with one `impl` of a generic trait fixes its arguments before the
            // call's are checked, so they are expected, and lent, as the `impl` takes them:
            // `a += b` for an `impl AddAssign<ref Reg>` lends `b`.
            let n = self.t.traits[trait_id.index()].params.len();
            if n > 0
                && let Some(owner) = owner
                && let Some(only) = self.only_trait_args(owner, trait_id)
            {
                for (slot, arg) in known[1..=n].iter_mut().zip(only) {
                    *slot = Some(arg);
                }
            }
        } else if let Some(s) = owner.and_then(|o| self.struct_of(o)) {
            let def = &self.t.types.structs[s.index()];
            if def.template.is_some() {
                for (slot, &arg) in known.iter_mut().zip(&def.args) {
                    *slot = Some(arg);
                }
            }
        }
        let name = self.name(self.ast.function(f).name).to_string();
        let mut found = self.infer(&generics, known, |this| {
            this.check_args(sig, receiver, args, span);
        });
        // A generic trait's arguments the call leaves open are the only ones `Self`
        // implements it with: `Oracle<4>` for a `Parity` with only that `impl`.
        if let Some(&trait_id) = self.t.fn_traits.get(&f) {
            let n = self.t.traits[trait_id.index()].params.len();
            if found[1..=n].iter().any(Option::is_none)
                && let Some(self_ty) = found[0]
                && let Some(only) = self.only_trait_args(self_ty, trait_id)
                && found[1..=n]
                    .iter()
                    .zip(&only)
                    .all(|(f, &o)| f.is_none_or(|f| f == o))
            {
                for (slot, o) in found[1..=n].iter_mut().zip(only) {
                    *slot = Some(o);
                }
            }
        }
        let type_args = self.settle(&generics, found, "call", span);
        self.check_bounds(&generics, &type_args, &name, span);
        self.check_fn_constraints(f, &generics, &type_args, &name, span);
        let ret = self.t.types.subst(sig.ret, &generics, &type_args);
        let ret = self.resolve_assoc(ret);
        self.record_call(id, f, type_args);
        ret
    }

    /// Records the type arguments of the call `id` of `f`. A call of a trait's function whose
    /// `Self` has an `impl` calls that `impl`'s function, so its body is analysed like any
    /// other's; through a bound, the `impl` is only known in each copy.
    fn record_call(&mut self, id: ExprId, f: FnId, type_args: Vec<Ty>) {
        if let Some((g, args)) = self.t.dispatch(&self.t.types, f, &type_args)
            && g != f
        {
            self.t.callees[id.index()] = Some(Callee::Fn(g));
            self.t.type_args.insert(id, args);
            return;
        }
        self.t.type_args.insert(id, type_args);
    }

    /// Checks arguments against `sig`'s parameters (preceded by `receiver`, for
    /// `Type::method(x, …)`), returning the call's type.
    fn check_args(&mut self, sig: &Sig, receiver: Option<Ty>, args: &[ExprId], span: Span) -> Ty {
        let params: Vec<Ty> = receiver
            .into_iter()
            .chain(sig.params.iter().copied())
            .collect();
        if params.len() != args.len() {
            let message = format!(
                "this takes {} argument{}, but {} {} given",
                params.len(),
                if params.len() == 1 { "" } else { "s" },
                args.len(),
                if args.len() == 1 { "was" } else { "were" }
            );
            self.error(span, message);
        }
        for (i, &arg) in args.iter().enumerate() {
            match params.get(i) {
                Some(&param) => {
                    let param = self.known(param);
                    self.expr(arg, Expect::Ty(param));
                }
                None => {
                    self.expr(arg, Expect::None);
                }
            }
        }
        sig.ret
    }

    fn skip_args(&mut self, args: &[ExprId]) -> Ty {
        for &arg in args {
            self.expr(arg, Expect::None);
        }
        Ty::ERROR
    }

    /// `Float(x)` and the other conversions.
    fn conversion(&mut self, id: ExprId, target: Ty, args: &[ExprId], span: Span) -> Ty {
        self.t.callees[id.index()] = Some(Callee::Convert(target));
        let [arg] = *args else {
            let message = format!("{} takes one value to convert", self.show(target));
            self.error(span, message);
            self.skip_args(args);
            return target;
        };
        // A literal takes the target type when it fits: `u8(5)`.
        let ty = self.expr(arg, Expect::Hint(target));
        let from = self.t.types.deref(ty);
        if !self.t.types.is_wildcard(from) && !prelude::converts(&self.t.types, from, target) {
            if let Some(from_id) = self.t.types.from_trait {
                let matched = if self.implements(target, TraitId(from_id), Some(&[ty])) {
                    Some(ty)
                } else if from != ty
                    && self.t.types.linearity(from) == Kind::Copyable
                    && self.implements(target, TraitId(from_id), Some(&[from]))
                {
                    self.coerce(arg, ty, from);
                    Some(from)
                } else {
                    None
                };
                if let Some(src_ty) = matched {
                    let from_fn = self.t.traits[from_id as usize].fns[0];
                    self.t.callees[id.index()] = Some(Callee::Fn(from_fn));
                    self.record_call(id, from_fn, vec![target, src_ty]);
                    return target;
                }
            }
            let message = format!(
                "{} cannot be converted to {}",
                self.show(from),
                self.show(target)
            );
            let help = if from.is_float() && target.is_integer() {
                Some("say how to round: `x.trunc()`, `x.round()`, `x.floor()` or `x.ceil()`".into())
            } else if from == Ty::BIT && target.is_float() {
                Some("convert `Bit` to `Int` first: `Float(Int(x))`".into())
            } else if from.is_complex() {
                Some("say which real number: `z.re()`, `z.im()` or `z.abs()`".into())
            } else if from.is_integer() && target.width().is_some() {
                let name = self.t.types.display(target, self.ast);
                Some(format!(
                    "not every value fits; `{name}::try_from(x)` gives a `Result` that says whether it did"
                ))
            } else {
                None
            };
            self.error(span, message).help = help;
        }
        target
    }

    /// `u8::try_from(n)`: any integer to a sized integer, as a `Result` (`spec/types.md` §4).
    fn try_conversion(&mut self, id: ExprId, target: Ty, args: &[ExprId], span: Span) -> Ty {
        self.t.callees[id.index()] = Some(Callee::TryConvert(target));
        let result = self.std_enum(vec![target, Ty::STRING]);
        let name = self.show(target);
        let [arg] = *args else {
            let message = format!("{name}::try_from takes one value to convert");
            self.error(span, message);
            self.skip_args(args);
            return result;
        };
        let ty = self.expr(arg, Expect::None);
        let from = self.t.types.deref(ty);
        if !self.t.types.is_wildcard(from) && !from.is_integer() {
            let message = format!(
                "only integers convert with `try_from`, not {}",
                self.show(from)
            );
            let diagnostic = self.error(span, message);
            if from.is_float() {
                diagnostic.help = Some("round it first, as in `x.round()`".into());
            }
        }
        result
    }

    /// `sample n { … }`: a `Distribution` of the block's results, with returned qubits
    /// measured.
    fn sample(&mut self, id: ExprId, shots: ExprId, body: BlockId) -> Ty {
        self.expr(shots, Expect::Ty(Ty::INT));
        let first_local = self.t.locals.len() as u32;
        // `break` and `continue` cannot leave the run either.
        let loops = std::mem::take(&mut self.loop_stack);
        self.runs += 1;
        let ty = self.block(body, Expect::None);
        self.runs -= 1;
        self.loop_stack = loops;
        self.t.runs.insert(id, Run { first_local, ty });
        if self.t.types.is_wildcard(ty) {
            return Ty::ERROR;
        }
        match self.measured_type(ty) {
            Ok(elem) => self.t.types.intern(TyKind::Distribution(elem)),
            Err(problem) => {
                let span = self.ast.block(body).span;
                let message = format!("`sample` cannot count results of type {}", self.show(ty));
                self.error(span, message).help = Some(problem.into());
                Ty::ERROR
            }
        }
    }

    /// A run's result type once its returned qubits are measured: each `Qubit` becomes a `Bit`.
    fn measured_type(&mut self, ty: Ty) -> Result<Ty, &'static str> {
        match self.t.types.kind(ty).clone() {
            TyKind::Qubit => Ok(Ty::BIT),
            TyKind::Array(elem, len) => {
                let elem = self.measured_type(elem)?;
                Ok(self.t.types.array(elem, len))
            }
            TyKind::SizedArray(elem, len) => {
                let elem = self.measured_type(elem)?;
                Ok(self.t.types.sized_array(elem, len))
            }
            TyKind::Tuple(elems) => {
                let elems = elems
                    .iter()
                    .map(|&t| self.measured_type(t))
                    .collect::<Result<Box<[Ty]>, _>>()?;
                Ok(self.t.types.intern(TyKind::Tuple(elems)))
            }
            TyKind::Struct(_) if !self.t.types.is_printable(ty) => Err(
                "a struct holding qubits cannot be counted; return its qubits in a tuple or array",
            ),
            TyKind::Ref { .. } => Err("references cannot be counted; return values"),
            _ if self.t.types.linearity(ty) == Kind::Copyable && self.t.types.is_printable(ty) => {
                Ok(ty)
            }
            _ => Err("only copyable classical values and qubits can be counted"),
        }
    }

    /// `print(…)` and `eprint(…)`: any number of printable values.
    fn print_call(&mut self, id: ExprId, stderr: bool, args: &[ExprId]) -> Ty {
        self.t.callees[id.index()] = Some(Callee::Builtin(Builtin::Print { stderr }));
        for &arg in args {
            let ty = self.expr(arg, Expect::None);
            self.require_printable(arg, ty);
        }
        Ty::UNIT
    }

    /// `Vec::new()` and `Vec::with_capacity(cap)`: element type from turbofish or expectation.
    fn vec_ctor_call(
        &mut self,
        id: ExprId,
        callee: ExprId,
        with_capacity: bool,
        args: &[ExprId],
        expect: Expect,
        span: Span,
    ) -> Ty {
        use prelude::StdOp;
        let op = if with_capacity {
            StdOp::VecWithCapacity
        } else {
            StdOp::VecNew
        };
        let given = self.ast.list(self.ast.path_args(callee)).to_vec();
        let elem = if !given.is_empty() {
            if given.len() != 1 {
                self.error(span, "`Vec` takes 1 type argument");
                self.skip_args(args);
                return Ty::ERROR;
            }
            let e = self.resolve_type_arg(given[0]);
            if !self.t.types.is_wildcard(e) && self.t.types.linearity(e) == Kind::Linear {
                let message = format!(
                    "a `Vec` holds classical values, not linear type {}",
                    self.show(e)
                );
                self.error(span, message);
            }
            e
        } else if let Some(exp) = expect.ty()
            && let TyKind::Vec(e) = *self.t.types.kind(self.t.types.deref(exp))
        {
            e
        } else {
            self.error(
                span,
                "cannot infer the element type of `Vec`; write `Vec::<T>::new()` or annotate the variable",
            );
            self.skip_args(args);
            return Ty::ERROR;
        };
        let vec_ty = self.t.types.vec_ty(elem);
        let params = if with_capacity { vec![Ty::INT] } else { vec![] };
        let sig = Sig::new(None, params, vec_ty, Reversible::Yes);
        self.t.callees[id.index()] = Some(Callee::Builtin(Builtin::Std(op)));
        self.check_args(&sig, None, args, span)
    }

    /// Free functions in `std::io`, `std::env`, and `std::fs` (`spec/std.md` §5–§6).
    fn std_free_call(&mut self, id: ExprId, text: &str, args: &[ExprId], span: Span) -> Ty {
        use prelude::StdOp::*;
        let (op, params, ret) = match text {
            "stdout" => (IoStdout, vec![], Ty::IO_STREAM),
            "stderr" => (IoStderr, vec![], Ty::IO_STREAM),
            "stdin" => (IoStdin, vec![], Ty::STDIN),
            "var" => {
                let ret = self.std_enum(vec![Ty::STRING]);
                (EnvVar, vec![Ty::STRING], ret)
            }
            "args" => {
                let ret = self.t.types.vec_ty(Ty::STRING);
                (EnvArgs, vec![], ret)
            }
            "current_dir" => {
                let ret = self.std_enum(vec![Ty::STRING, Ty::STRING]);
                (EnvCurrentDir, vec![], ret)
            }
            "read_to_string" => {
                let ret = self.std_enum(vec![Ty::STRING, Ty::STRING]);
                (FsReadToString, vec![Ty::STRING], ret)
            }
            "read" => {
                let bytes = self.t.types.vec_ty(Ty::U8);
                let ret = self.std_enum(vec![bytes, Ty::STRING]);
                (FsRead, vec![Ty::STRING], ret)
            }
            "write" => {
                let ret = self.std_enum(vec![Ty::UNIT, Ty::STRING]);
                (FsWrite, vec![Ty::STRING, Ty::STRING], ret)
            }
            "write_bytes" => {
                let bytes = self.t.types.vec_ty(Ty::U8);
                let ref_bytes = self.t.types.reference(false, bytes);
                let ret = self.std_enum(vec![Ty::UNIT, Ty::STRING]);
                (FsWriteBytes, vec![Ty::STRING, ref_bytes], ret)
            }
            "exists" => (FsExists, vec![Ty::STRING], Ty::BOOL),
            "create_dir_all" => {
                let ret = self.std_enum(vec![Ty::UNIT, Ty::STRING]);
                (FsCreateDirAll, vec![Ty::STRING], ret)
            }
            "remove_file" => {
                let ret = self.std_enum(vec![Ty::UNIT, Ty::STRING]);
                (FsRemoveFile, vec![Ty::STRING], ret)
            }
            _ => unreachable!("unexpected std free function `{text}`"),
        };
        let sig = Sig::new(None, params, ret, Reversible::No);
        self.t.callees[id.index()] = Some(Callee::Builtin(Builtin::Std(op)));
        self.check_args(&sig, None, args, span)
    }

    /// Methods and associated functions on `Vec<T>`, `String`, `IoStream`, `Stdin`,
    /// `TcpStream`, and `TcpListener` (`spec/std.md` §5–§6).
    fn std_method(&mut self, ty: Ty, name: &str) -> Option<(prelude::StdOp, Sig)> {
        use Reversible::*;
        use prelude::StdOp::*;
        match self.t.types.kind(ty).clone() {
            TyKind::Vec(elem) => {
                let ref_self = Some(OwnKind::Ref);
                let mut_self = Some(OwnKind::Mut);
                let (op, recv, params, ret) = match name {
                    "len" => (VecLen, ref_self, vec![], Ty::INT),
                    "is_empty" => (VecIsEmpty, ref_self, vec![], Ty::BOOL),
                    "push" => (VecPush, mut_self, vec![elem], Ty::UNIT),
                    "pop" => {
                        let opt = self.std_enum(vec![elem]);
                        (VecPop, mut_self, vec![], opt)
                    }
                    "get" => {
                        let opt = self.std_enum(vec![elem]);
                        (VecGet, ref_self, vec![Ty::INT], opt)
                    }
                    "set" => (VecSet, mut_self, vec![Ty::INT, elem], Ty::UNIT),
                    "clear" => (VecClear, mut_self, vec![], Ty::UNIT),
                    "extend" => {
                        let ref_vec = self.t.types.reference(false, ty);
                        (VecExtend, mut_self, vec![ref_vec], Ty::UNIT)
                    }
                    "clone" => (VecClone, ref_self, vec![], ty),
                    _ => return None,
                };
                Some((op, Sig::new(recv, params, ret, Yes)))
            }
            TyKind::String => {
                let ref_self = Some(OwnKind::Ref);
                let (op, recv, params, ret) = match name {
                    "len" => (StrLen, ref_self, vec![], Ty::INT),
                    "is_empty" => (StrIsEmpty, ref_self, vec![], Ty::BOOL),
                    "contains" => (StrContains, ref_self, vec![Ty::STRING], Ty::BOOL),
                    "starts_with" => (StrStartsWith, ref_self, vec![Ty::STRING], Ty::BOOL),
                    "ends_with" => (StrEndsWith, ref_self, vec![Ty::STRING], Ty::BOOL),
                    "trim" => (StrTrim, ref_self, vec![], Ty::STRING),
                    "split" => {
                        let ret = self.t.types.vec_ty(Ty::STRING);
                        (StrSplit, ref_self, vec![Ty::STRING], ret)
                    }
                    "lines" => {
                        let ret = self.t.types.vec_ty(Ty::STRING);
                        (StrLines, ref_self, vec![], ret)
                    }
                    "chars" => {
                        let ret = self.t.types.vec_ty(Ty::STRING);
                        (StrChars, ref_self, vec![], ret)
                    }
                    "replace" => (
                        StrReplace,
                        ref_self,
                        vec![Ty::STRING, Ty::STRING],
                        Ty::STRING,
                    ),
                    "substring" => {
                        let opt = self.std_enum(vec![Ty::STRING]);
                        (StrSubstring, ref_self, vec![Ty::INT, Ty::INT], opt)
                    }
                    "find" => {
                        let opt = self.std_enum(vec![Ty::INT]);
                        (StrFind, ref_self, vec![Ty::STRING], opt)
                    }
                    "to_uppercase" => (StrToUpper, ref_self, vec![], Ty::STRING),
                    "to_lowercase" => (StrToLower, ref_self, vec![], Ty::STRING),
                    "as_bytes" => {
                        let ret = self.t.types.vec_ty(Ty::U8);
                        (StrAsBytes, ref_self, vec![], ret)
                    }
                    "parse_int" => {
                        let res = self.std_enum(vec![Ty::INT, Ty::STRING]);
                        (StrParseInt, ref_self, vec![], res)
                    }
                    "parse_float" => {
                        let res = self.std_enum(vec![Ty::FLOAT, Ty::STRING]);
                        (StrParseFloat, ref_self, vec![], res)
                    }
                    "repeat" => (StrRepeat, ref_self, vec![Ty::INT], Ty::STRING),
                    "from_utf8" => {
                        let bytes = self.t.types.vec_ty(Ty::U8);
                        let ref_bytes = self.t.types.reference(false, bytes);
                        let res = self.std_enum(vec![Ty::STRING, Ty::STRING]);
                        (StrFromUtf8, None, vec![ref_bytes], res)
                    }
                    "join" => {
                        let parts = self.t.types.vec_ty(Ty::STRING);
                        let ref_parts = self.t.types.reference(false, parts);
                        (StrJoin, None, vec![ref_parts, Ty::STRING], Ty::STRING)
                    }
                    _ => return None,
                };
                Some((op, Sig::new(recv, params, ret, Yes)))
            }
            TyKind::IoStream => {
                let ref_self = Some(OwnKind::Ref);
                let (op, params, ret) = match name {
                    "lock" => (IoLock, vec![], Ty::IO_STREAM),
                    "write" => {
                        let res = self.std_enum(vec![Ty::UNIT, Ty::STRING]);
                        (IoWrite, vec![Ty::STRING], res)
                    }
                    "flush" => {
                        let res = self.std_enum(vec![Ty::UNIT, Ty::STRING]);
                        (IoFlush, vec![], res)
                    }
                    _ => return None,
                };
                Some((op, Sig::new(ref_self, params, ret, No)))
            }
            TyKind::Stdin => {
                let ref_self = Some(OwnKind::Ref);
                let (op, ret) = match name {
                    "read_line" => (IoReadLine, self.std_enum(vec![Ty::STRING, Ty::STRING])),
                    "read_to_string" => {
                        (IoReadToString, self.std_enum(vec![Ty::STRING, Ty::STRING]))
                    }
                    _ => return None,
                };
                Some((op, Sig::new(ref_self, vec![], ret, No)))
            }
            TyKind::TcpStream => {
                let ref_self = Some(OwnKind::Ref);
                let (op, recv, params, ret) = match name {
                    "connect" => {
                        let res = self.std_enum(vec![Ty::TCP_STREAM, Ty::STRING]);
                        (NetTcpConnect, None, vec![Ty::STRING], res)
                    }
                    "read" => {
                        let bytes = self.t.types.vec_ty(Ty::U8);
                        let res = self.std_enum(vec![bytes, Ty::STRING]);
                        (NetTcpRead, ref_self, vec![Ty::INT], res)
                    }
                    "read_to_string" => {
                        let res = self.std_enum(vec![Ty::STRING, Ty::STRING]);
                        (NetTcpReadToString, ref_self, vec![], res)
                    }
                    "write" => {
                        let bytes = self.t.types.vec_ty(Ty::U8);
                        let ref_bytes = self.t.types.reference(false, bytes);
                        let res = self.std_enum(vec![Ty::INT, Ty::STRING]);
                        (NetTcpWrite, ref_self, vec![ref_bytes], res)
                    }
                    "write_str" => {
                        let res = self.std_enum(vec![Ty::INT, Ty::STRING]);
                        (NetTcpWriteStr, ref_self, vec![Ty::STRING], res)
                    }
                    "flush" => {
                        let res = self.std_enum(vec![Ty::UNIT, Ty::STRING]);
                        (NetTcpFlush, ref_self, vec![], res)
                    }
                    "shutdown" => {
                        let res = self.std_enum(vec![Ty::UNIT, Ty::STRING]);
                        (NetTcpShutdown, ref_self, vec![], res)
                    }
                    "close" => (NetTcpClose, Some(OwnKind::Mv), vec![], Ty::UNIT),
                    _ => return None,
                };
                Some((op, Sig::new(recv, params, ret, No)))
            }
            TyKind::TcpListener => {
                let ref_self = Some(OwnKind::Ref);
                let (op, recv, params, ret) = match name {
                    "bind" => {
                        let res = self.std_enum(vec![Ty::TCP_LISTENER, Ty::STRING]);
                        (NetListenerBind, None, vec![Ty::STRING], res)
                    }
                    "local_addr" => {
                        let res = self.std_enum(vec![Ty::STRING, Ty::STRING]);
                        (NetListenerLocalAddr, ref_self, vec![], res)
                    }
                    "accept" => {
                        let res = self.std_enum(vec![Ty::TCP_STREAM, Ty::STRING]);
                        (NetListenerAccept, ref_self, vec![], res)
                    }
                    "close" => (NetListenerClose, Some(OwnKind::Mv), vec![], Ty::UNIT),
                    _ => return None,
                };
                Some((op, Sig::new(recv, params, ret, No)))
            }
            _ => None,
        }
    }

    /// `qasm("…")`: inline OpenQASM (`spec/interop.md` §4).
    fn qasm_call(&mut self, id: ExprId, args: &[ExprId], span: Span) -> Ty {
        self.t.callees[id.index()] = Some(Callee::Builtin(Builtin::Qasm));
        if args.len() != 1 {
            self.error(
                span,
                format!(
                    "`qasm` takes 1 argument (a string literal), but {} {} given",
                    args.len(),
                    if args.len() == 1 { "was" } else { "were" }
                ),
            );
            self.skip_args(args);
            return Ty::UNIT;
        }
        let arg = args[0];
        let ExprKind::Str(parts) = self.ast.expr(arg).kind else {
            self.expr(arg, Expect::None);
            self.error(self.ast.expr(arg).span, "`qasm` takes a string literal");
            return Ty::UNIT;
        };
        self.t.expr_types[arg.index()] = Ty::STRING;
        for part in self.ast.list(parts) {
            let StrPart::Value { expr, spec } = *part else {
                continue;
            };
            let pspan = self.ast.expr(expr).span;
            if spec.is_some() {
                self.error(
                    pspan,
                    "inline OpenQASM placeholders do not take format specs",
                );
            }
            let ty = self.expr(expr, Expect::None);
            if self.t.types.is_wildcard(ty) {
                continue;
            }
            let is_qubit_mut = ty == Ty::QUBIT
                || matches!(
                    self.t.types.kind(ty),
                    TyKind::Ref {
                        mutable: true,
                        inner: Ty::QUBIT,
                    }
                );
            let is_qubit_ref = matches!(
                self.t.types.kind(ty),
                TyKind::Ref {
                    mutable: false,
                    inner: Ty::QUBIT,
                }
            );
            if is_qubit_mut {
                if !matches!(
                    self.ast.expr(expr).kind,
                    ExprKind::Name(_)
                        | ExprKind::Field { .. }
                        | ExprKind::TupleIndex { .. }
                        | ExprKind::Index { .. }
                ) {
                    self.error(
                        pspan,
                        "inline OpenQASM qubit placeholders must name a qubit place",
                    );
                }
            } else if is_qubit_ref {
                self.error(
                    pspan,
                    "inline OpenQASM needs mutable access to qubits, not `ref Qubit`",
                );
            } else {
                let inner = self.t.types.deref(ty);
                if !(inner.is_float() || inner.is_integer() || matches!(inner, Ty::BIT | Ty::BOOL))
                {
                    let message = format!(
                        "inline OpenQASM placeholder must be a `Qubit` or classical scalar, not {}",
                        self.show(ty)
                    );
                    self.error(pspan, message);
                }
            }
        }
        Ty::UNIT
    }

    fn require_printable(&mut self, expr: ExprId, ty: Ty) {
        if self.t.types.is_wildcard(ty) || self.t.types.is_printable(ty) {
            return;
        }
        let span = self.ast.expr(expr).span;
        let message = format!("{} cannot be printed", self.show(ty));
        let quantum = self.t.types.linearity(self.t.types.deref(ty)) == crate::ty::Kind::Linear;
        let diagnostic = self.error(span, message);
        if quantum {
            diagnostic.help = Some("measure qubits first, and print the result".into());
        }
    }

    /// A string literal's interpolated values, checked against their format specs.
    fn string(&mut self, parts: List<StrPart>) -> Ty {
        for part in self.ast.list(parts) {
            let StrPart::Value { expr, spec } = *part else {
                continue;
            };
            let ty = self.expr(expr, Expect::None);
            self.require_printable(expr, ty);
            let ty = self.t.types.deref(ty);
            let Some(spec) = spec else { continue };
            if self.t.types.is_wildcard(ty) {
                continue;
            }
            let numeric = ty.is_number();
            let problem = match spec.kind {
                Some(FormatKind::Exponent) if !ty.is_float() => Some("`e` applies to floats"),
                Some(
                    FormatKind::Binary | FormatKind::Octal | FormatKind::Hex | FormatKind::HexUpper,
                ) if !ty.is_integer() => Some("`b`, `o`, `x` and `X` apply to integers"),
                _ if spec.precision.is_some() && !ty.is_float() && !ty.is_complex() => {
                    Some("a precision applies to floats and complex numbers")
                }
                _ if spec.plus && !numeric => Some("`+` applies to numbers"),
                _ if spec.zero && !numeric => Some("`0` padding applies to numbers"),
                _ => None,
            };
            if let Some(problem) = problem {
                let message = format!("this format spec does not apply to {}", self.show(ty));
                self.error(spec.span, message).help = Some(problem.into());
            }
        }
        Ty::STRING
    }

    /// `amplitudes(r)`: lends a qubit or an array of at most 20, and gives its 2^N amplitudes
    /// (`spec/std.md` §2).
    fn amplitudes_fn(&mut self, id: ExprId, args: &[ExprId], span: Span) -> Ty {
        self.t.callees[id.index()] = Some(Callee::Builtin(Builtin::Amplitudes));
        let [arg] = *args else {
            self.error(span, "`amplitudes` takes one qubit or array of qubits");
            self.skip_args(args);
            return Ty::ERROR;
        };
        let found = self.expr(arg, Expect::None);
        let ty = self.t.types.deref(found);
        let qubits = match (ty, self.array_of(ty)) {
            (Ty::QUBIT, _) => 1,
            (_, Some((Ty::QUBIT, len))) => len,
            _ if self.t.types.is_wildcard(ty) => return Ty::ERROR,
            _ => {
                let message = format!(
                    "`amplitudes` takes a qubit or an array of qubits, but this is {}",
                    self.show(ty)
                );
                let span = self.ast.expr(arg).span;
                self.error(span, message);
                return Ty::ERROR;
            }
        };
        if qubits > 20 {
            let span = self.ast.expr(arg).span;
            self.error(
                span,
                "`amplitudes` shows at most 20 qubits: 2^20 amplitudes",
            );
            return Ty::ERROR;
        }
        // Lent, as `describe(e)` lends `e`.
        let lent = self.t.types.reference(false, ty);
        self.coerce(arg, found, lent);
        self.t.types.array(Ty::COMPLEX, 1 << qubits)
    }

    /// `fft(x)` and `ifft(x)`: a `[Complex; N]` or `[c32; N]` to the same (`spec/std.md` §3).
    fn fourier_fn(&mut self, id: ExprId, inverse: bool, args: &[ExprId], span: Span) -> Ty {
        let math = if inverse { Math::Ifft } else { Math::Fft };
        self.t.callees[id.index()] = Some(Callee::Builtin(Builtin::Math(math)));
        let name = if inverse { "ifft" } else { "fft" };
        let [arg] = *args else {
            self.error(span, format!("`{name}` takes one array of complex numbers"));
            self.skip_args(args);
            return Ty::ERROR;
        };
        // `fft([1.0, 0.0])`: literals take the type expected, `Complex` unless said otherwise.
        let hint = match self.ast.expr(arg).kind {
            ExprKind::Array(elems) => {
                let len = self.ast.list(elems).len() as u64;
                Expect::Hint(self.t.types.array(Ty::COMPLEX, len))
            }
            _ => Expect::None,
        };
        let found = self.expr(arg, hint);
        let ty = self.t.types.deref(found);
        match self.array_of(ty) {
            Some((elem, len)) if elem.is_complex() && len > 0 => {
                self.coerce(arg, found, ty);
                ty
            }
            _ if self.t.types.is_wildcard(ty) => Ty::ERROR,
            _ => {
                let message = format!(
                    "`{name}` takes a non-empty `[Complex; N]` or `[c32; N]`, but this is {}",
                    self.show(ty)
                );
                let span = self.ast.expr(arg).span;
                self.error(span, message);
                Ty::ERROR
            }
        }
    }

    /// The free function `measure_reset`, on a mutable qubit or array of qubits.
    fn measure_reset_fn(&mut self, id: ExprId, args: &[ExprId], span: Span) -> Ty {
        self.t.callees[id.index()] = Some(Callee::Builtin(Builtin::MeasureReset));
        let [arg] = *args else {
            self.error(span, "`measure_reset` takes one qubit or array of qubits");
            self.skip_args(args);
            return Ty::ERROR;
        };
        let found = self.expr(arg, Expect::None);
        let base = self.t.types.deref(found);
        if self.t.types.is_wildcard(base) {
            return Ty::ERROR;
        }
        let ret = if base == Ty::QUBIT {
            Ty::BIT
        } else if matches!(
            self.t.types.kind(base),
            TyKind::Array(Ty::QUBIT, _) | TyKind::SizedArray(Ty::QUBIT, _)
        ) {
            self.t.types.measured(base).unwrap_or(Ty::ERROR)
        } else {
            let message = format!(
                "`measure_reset` takes a qubit or `[Qubit; N]`, but this is {}",
                self.show(found)
            );
            self.error(self.ast.expr(arg).span, message);
            return Ty::ERROR;
        };
        let expected = self.t.types.reference(true, base);
        self.coerce(arg, found, expected);
        ret
    }

    /// The free function `measure`, on a qubit or an array of qubits.
    fn measure_fn(&mut self, id: ExprId, args: &[ExprId], span: Span) -> Ty {
        self.t.callees[id.index()] = Some(Callee::Builtin(Builtin::Measure));
        let [arg] = *args else {
            self.error(span, "`measure` takes one qubit or array of qubits");
            self.skip_args(args);
            return Ty::ERROR;
        };
        let ty = self.expr(arg, Expect::None);
        // `measure(x)` for anything that implements `Measure`: the trait's function.
        if let Some(m) = self.t.types.measure
            && !self.t.types.is_measurable(ty)
            && (self.implements(ty, TraitId(m), None) || self.infer_bound(ty, TraitId(m), span))
        {
            let f = self.t.traits[m as usize].fns[0];
            self.t.callees[id.index()] = Some(Callee::Fn(f));
            self.record_call(id, f, vec![ty]);
            let result = self.t.traits[m as usize].assoc[0].0;
            let ret = self.t.types.intern(TyKind::Assoc {
                base: ty,
                trait_index: m,
                args: Box::new([]),
                name: result,
                copy: true,
            });
            return self.resolve_assoc(ret);
        }
        if let Some(bits) = self.t.types.measured(ty) {
            return bits;
        }
        if !self.t.types.is_wildcard(ty) {
            let message = format!(
                "`measure` takes a qubit or an array of qubits, but this is {}",
                self.show(ty)
            );
            let span = self.ast.expr(arg).span;
            self.error(span, message).help =
                Some("a type of your own can measure with an `impl` of `Measure`".into());
        }
        Ty::ERROR
    }

    /// `split::<K>(a)`: splits `[T; N]` into `([T; K], [T; N - K])` (`spec/ownership.md` §10).
    fn split_fn(
        &mut self,
        id: ExprId,
        callee: ExprId,
        args: &[ExprId],
        expect: Expect,
        span: Span,
    ) -> Ty {
        self.t.callees[id.index()] = Some(Callee::Builtin(Builtin::Split));
        let [arg] = *args else {
            self.error(span, "`split` takes 1 argument (an array)");
            return self.skip_args(args);
        };
        let arr_ty = self.expr(arg, Expect::None);
        let base = self.t.types.deref(arr_ty);
        if self.t.types.is_wildcard(base) {
            return Ty::ERROR;
        }
        if base != arr_ty {
            if self.t.types.linearity(base) == Kind::Copyable {
                self.coerce(arg, arr_ty, base);
            } else {
                self.error(
                    self.ast.expr(arg).span,
                    "`split` takes an owned array, not a reference to non-`Copy` elements",
                )
                .help = Some("pass the owned array with `mv`".into());
                return Ty::ERROR;
            }
        }
        let (elem, len) = match *self.t.types.kind(base) {
            TyKind::Array(elem, n) => (elem, self.t.types.intern(TyKind::Size(n))),
            TyKind::SizedArray(elem, len) => (elem, len),
            _ => {
                let message = format!("`split` takes an array, not {}", self.show(base));
                self.error(self.ast.expr(arg).span, message);
                return Ty::ERROR;
            }
        };
        let given = self.ast.list(self.ast.path_args(callee)).to_vec();
        let k = if !given.is_empty() {
            if given.len() != 1 {
                self.error(
                    span,
                    "`split` takes 1 size argument, as in `split::<2>(mv r)`",
                );
                return Ty::ERROR;
            }
            let size = self.resolve_type_arg(given[0]);
            if !self.t.types.is_wildcard(size) && !self.t.types.is_size(size) {
                self.error(
                    span,
                    "`split` expects a constant integer size, as in `split::<2>(mv r)`",
                );
                return Ty::ERROR;
            }
            size
        } else if let Some(want) = expect.ty()
            && let TyKind::Tuple(elems) = self.t.types.kind(self.t.types.deref(want)).clone()
            && elems.len() == 2
        {
            match *self.t.types.kind(elems[0]) {
                TyKind::Array(_, n) => self.t.types.intern(TyKind::Size(n)),
                TyKind::SizedArray(_, k) => k,
                _ => {
                    self.error(
                        span,
                        "cannot tell where to split the array; write `split::<K>(…)`",
                    );
                    return Ty::ERROR;
                }
            }
        } else {
            self.error(
                span,
                "cannot tell where to split the array; write `split::<K>(…)`",
            );
            return Ty::ERROR;
        };
        if self.t.types.is_wildcard(k) {
            return Ty::ERROR;
        }
        let Some(rem) = self.t.types.size_sub(len, k) else {
            let message = format!(
                "cannot split an array of length {} at {}",
                self.t.types.display(len, self.ast),
                self.t.types.display(k, self.ast)
            );
            self.error(span, message);
            return Ty::ERROR;
        };
        let left = self.t.types.sized_array(elem, k);
        let right = self.t.types.sized_array(elem, rem);
        self.t.types.intern(TyKind::Tuple(Box::new([left, right])))
    }

    /// `concat(a, b)` or `a.concat(b)`: joins `[T; N]` and `[T; M]` into `[T; N + M]`.
    fn concat_fn(
        &mut self,
        id: ExprId,
        receiver: Option<(ExprId, Ty)>,
        args: &[ExprId],
        span: Span,
    ) -> Ty {
        self.t.callees[id.index()] = Some(Callee::Builtin(Builtin::Concat));
        let (a_expr, a_base, b_expr) = match receiver {
            Some((recv, base)) => {
                self.t.receivers[id.index()] = Some(OwnKind::Mv);
                let [b] = *args else {
                    self.error(span, "`concat` takes 1 argument (an array)");
                    return self.skip_args(args);
                };
                (recv, base, b)
            }
            None => {
                let [a, b] = *args else {
                    self.error(span, "`concat` takes 2 arguments (two arrays)");
                    return self.skip_args(args);
                };
                let at = self.expr(a, Expect::None);
                let ab = self.t.types.deref(at);
                if ab != at {
                    if self.t.types.linearity(ab) == Kind::Copyable {
                        self.coerce(a, at, ab);
                    } else {
                        self.error(
                            self.ast.expr(a).span,
                            "`concat` takes an owned array, not a reference to non-`Copy` elements",
                        )
                        .help = Some("pass the owned array with `mv`".into());
                        self.expr(b, Expect::None);
                        return Ty::ERROR;
                    }
                }
                (a, ab, b)
            }
        };
        if self.t.types.is_wildcard(a_base) {
            self.expr(b_expr, Expect::None);
            return Ty::ERROR;
        }
        let (elem_a, len_a) = match *self.t.types.kind(a_base) {
            TyKind::Array(elem, n) => (elem, self.t.types.intern(TyKind::Size(n))),
            TyKind::SizedArray(elem, len) => (elem, len),
            _ => {
                let message = format!("`concat` takes an array, not {}", self.show(a_base));
                self.error(self.ast.expr(a_expr).span, message);
                self.expr(b_expr, Expect::None);
                return Ty::ERROR;
            }
        };
        let b_ty = self.expr(b_expr, Expect::None);
        let b_base = self.t.types.deref(b_ty);
        if self.t.types.is_wildcard(b_base) {
            return Ty::ERROR;
        }
        if b_base != b_ty {
            if self.t.types.linearity(b_base) == Kind::Copyable {
                self.coerce(b_expr, b_ty, b_base);
            } else {
                self.error(
                    self.ast.expr(b_expr).span,
                    "`concat` takes an owned array, not a reference to non-`Copy` elements",
                )
                .help = Some("pass the owned array with `mv`".into());
                return Ty::ERROR;
            }
        }
        let (elem_b, len_b) = match *self.t.types.kind(b_base) {
            TyKind::Array(elem, n) => (elem, self.t.types.intern(TyKind::Size(n))),
            TyKind::SizedArray(elem, len) => (elem, len),
            _ => {
                let message = format!("`concat` takes an array, not {}", self.show(b_base));
                self.error(self.ast.expr(b_expr).span, message);
                return Ty::ERROR;
            }
        };
        if elem_a != elem_b
            && !self.t.types.is_wildcard(elem_a)
            && !self.t.types.is_wildcard(elem_b)
        {
            let message = format!(
                "cannot concatenate arrays of {} and {}",
                self.show(elem_a),
                self.show(elem_b)
            );
            self.error(span, message);
            return Ty::ERROR;
        }
        let Some(total) = self.t.types.size_add(len_a, len_b) else {
            self.error(span, "this array length is too large");
            return Ty::ERROR;
        };
        self.t.types.sized_array(elem_a, total)
    }

    /// Extracts `(param_tys, ret_ty)` expected of a closure from `expect` (when passed to a
    /// parameter bounded by `Fn`, `FnMut`, or `FnOnce`).
    fn expected_fn_sig(&mut self, expect: Expect) -> Option<(Vec<Ty>, Option<Ty>)> {
        let want = self.t.types.deref(expect.ty()?);
        let bounds = self.param_bounds.get(&want)?.clone();
        for (tid, args) in bounds {
            if self.t.types.fn_trait_kind(tid.0).is_some()
                && let [args_tuple] = args.as_slice()
            {
                let args_tuple = self.known(*args_tuple);
                let param_tys = match self.t.types.kind(args_tuple).clone() {
                    TyKind::Unit => Vec::new(),
                    TyKind::Tuple(elems) => elems.into_vec(),
                    _ => continue,
                };
                let ret_ty = self
                    .param_assoc
                    .iter()
                    .find(|((p, t, a, n), _)| {
                        *p == want && *t == tid && *a == args && self.name(*n) == "Output"
                    })
                    .map(|(_, &ty)| ty)
                    .map(|ty| self.known(ty));
                return Some((param_tys, ret_ty));
            }
        }
        None
    }

    /// Checks a closure expression `[mv] |params| [-> ret] body` (`spec/types.md` §6).
    #[allow(clippy::too_many_arguments)]
    fn closure_expr(
        &mut self,
        id: ExprId,
        is_move: bool,
        params: List<ClosureParam>,
        ret: Option<TypeId>,
        body: ExprId,
        expect: Expect,
        span: Span,
    ) -> Ty {
        let expected_sig = self.expected_fn_sig(expect);
        let param_list = self.ast.list(params).to_vec();
        let mut param_tys = Vec::with_capacity(param_list.len());
        let mut param_locals = Vec::with_capacity(param_list.len());

        let scope_mark = self.scope.len();
        let explicit_ret = ret.map(|t| self.resolve_type(t));
        let expected_ret = explicit_ret.or_else(|| expected_sig.as_ref().and_then(|(_, r)| *r));
        let unannotated_ret = expected_ret.is_none();
        self.closure_stack.push(ClosureCtx {
            scope_mark,
            captures: Vec::new(),
            unannotated_ret,
            inferred_ret: None,
        });

        for (i, p) in param_list.iter().enumerate() {
            let ty = if let Some(ty_id) = p.ty {
                self.resolve_type(ty_id)
            } else if let Some((ref exp_params, _)) = expected_sig
                && let Some(&exp_ty) = exp_params.get(i)
                && !self.t.types.is_wildcard(exp_ty)
            {
                exp_ty
            } else {
                let message = format!(
                    "cannot infer the type of closure parameter `{}`",
                    self.name(p.name)
                );
                self.error(p.span, message).help =
                    Some(format!("annotate it, as in `|{}: Int|`", self.name(p.name)));
                Ty::ERROR
            };
            param_tys.push(ty);
            let local = self.declare(p.name, ty, false, p.name_span);
            param_locals.push(local);
        }

        let saved_ret = std::mem::replace(&mut self.ret, expected_ret.unwrap_or(Ty::ERROR));
        let saved_loops = std::mem::take(&mut self.loop_stack);
        let saved_runs = std::mem::replace(&mut self.runs, 0);
        let saved_with = std::mem::replace(&mut self.in_with, 0);
        let saved_adj = std::mem::replace(&mut self.in_adj, 0);

        let body_expect = match expected_ret {
            Some(Ty::UNIT) => Expect::Discard,
            Some(r) if !self.t.types.is_wildcard(r) => Expect::Ty(r),
            _ => Expect::None,
        };
        let body_ty = self.expr(body, body_expect);
        let ctx = self.closure_stack.pop().expect("balanced closure stack");
        let ret_ty = match explicit_ret {
            Some(r) => r,
            None => {
                if let Some(inferred) = ctx.inferred_ret {
                    if !self.t.types.is_wildcard(body_ty)
                        && body_ty != Ty::NEVER
                        && body_ty != inferred
                    {
                        let msg = format!(
                            "mismatched return types in closure: expected {}, found {}",
                            self.show(inferred),
                            self.show(body_ty)
                        );
                        self.error(self.ast.expr(body).span, msg);
                    }
                    inferred
                } else if self.t.types.is_wildcard(body_ty) {
                    expected_ret.unwrap_or(Ty::UNIT)
                } else {
                    body_ty
                }
            }
        };

        self.ret = saved_ret;
        self.loop_stack = saved_loops;
        self.runs = saved_runs;
        self.in_with = saved_with;
        self.in_adj = saved_adj;
        self.scope.truncate(scope_mark);

        // Classify captures and derive highest satisfied function trait (`Fn`, `FnMut`, `FnOnce`).
        let mut kind = crate::ty::FnKind::Fn;
        let mut captures = Vec::with_capacity(ctx.captures.len());
        let mut fields = Vec::with_capacity(ctx.captures.len());
        for (outer, inner, ty, cspan) in ctx.captures {
            let (mutated, moved) = self.scan_capture_usage(body, inner);
            let lin = self.t.types.linearity(ty);
            let (mode, field_ty) = if ((moved || is_move) && lin == Kind::Linear)
                || (moved && lin != Kind::Copyable)
            {
                kind = crate::ty::FnKind::FnOnce;
                (CaptureMode::Move, ty)
            } else if is_move {
                if (mutated || lin != Kind::Copyable) && kind > crate::ty::FnKind::FnMut {
                    kind = crate::ty::FnKind::FnMut;
                }
                (CaptureMode::Move, ty)
            } else if mutated {
                if kind > crate::ty::FnKind::FnMut {
                    kind = crate::ty::FnKind::FnMut;
                }
                (CaptureMode::Mut, self.t.types.reference(true, ty))
            } else if lin == Kind::Copyable {
                (CaptureMode::Copy, ty)
            } else {
                (CaptureMode::Ref, self.t.types.reference(false, ty))
            };
            let cname = self.t.local(outer).name;
            fields.push((cname, field_ty));
            captures.push(Capture {
                outer,
                inner,
                mode,
                ty,
                field_ty,
                span: cspan,
            });
        }

        // Build anonymous struct holding the capture environment.
        let struct_id = StructId::from_index(self.t.types.structs.len());
        let owner_fn = self.current_fn.unwrap_or(FnId::from_index(0));
        let (env_generics, cname) = match self.current_fn {
            Some(f) => (
                self.t.fns[f.index()].generics.clone(),
                self.ast.function(f).name,
            ),
            None => {
                let fallback = self
                    .ast
                    .symbols
                    .get("main")
                    .or_else(|| self.ast.all_fns().first().map(|f| f.name))
                    .unwrap_or_else(|| self.ast.symbols.get("_").expect("interned"));
                (Vec::new(), fallback)
            }
        };
        self.t.types.structs.push(crate::ty::StructDef {
            name: cname,
            span,
            fields,
            variants: None,
            bare: false,
            args: env_generics,
            template: None,
            is_extern_c: false,
        });
        let struct_ty = self.t.types.struct_ty(struct_id);
        self.t.closures.insert(
            id,
            ClosureInfo {
                struct_id,
                kind,
                captures,
                params: param_locals,
                param_tys,
                ret: ret_ty,
                is_move,
                body,
                owner_fn,
            },
        );
        self.t.closure_by_struct.insert(struct_id, id);
        struct_ty
    }

    /// Scans `expr` to determine whether captured local `inner` is mutated or moved.
    fn scan_capture_usage(&self, expr: ExprId, inner: LocalId) -> (bool, bool) {
        let mut mutated = false;
        let mut moved = false;
        self.scan_expr_usage(expr, inner, &mut mutated, &mut moved);
        (mutated, moved)
    }

    fn place_is_local(&self, mut expr: ExprId, target: LocalId) -> bool {
        loop {
            match self.ast.expr(expr).kind {
                ExprKind::Name(_) => return self.t.res[expr.index()] == Res::Local(target),
                ExprKind::Field { base, .. }
                | ExprKind::TupleIndex { base, .. }
                | ExprKind::Index { base, .. } => expr = base,
                ExprKind::Own { place, .. } => expr = place,
                _ => return false,
            }
        }
    }

    fn scan_block_usage(
        &self,
        block: BlockId,
        inner: LocalId,
        mutated: &mut bool,
        moved: &mut bool,
    ) {
        for &stmt in self.ast.list(self.ast.block(block).stmts) {
            match self.ast.stmt(stmt).kind {
                StmtKind::Assign { place, value, .. } => {
                    if self.place_is_local(place, inner) {
                        *mutated = true;
                    }
                    self.scan_expr_usage(place, inner, mutated, moved);
                    self.scan_expr_usage(value, inner, mutated, moved);
                }
                StmtKind::Let { init, .. } => self.scan_expr_usage(init, inner, mutated, moved),
                StmtKind::Return(Some(e)) | StmtKind::Break(Some(e)) => {
                    self.scan_expr_usage(e, inner, mutated, moved);
                }
                StmtKind::Assert { cond, msg } => {
                    self.scan_expr_usage(cond, inner, mutated, moved);
                    if let Some(m) = msg {
                        self.scan_expr_usage(m, inner, mutated, moved);
                    }
                }
                StmtKind::Expr { expr, .. } => self.scan_expr_usage(expr, inner, mutated, moved),
                StmtKind::Return(None) | StmtKind::Break(None) | StmtKind::Continue => {}
            }
        }
    }

    fn scan_expr_usage(&self, expr: ExprId, inner: LocalId, mutated: &mut bool, moved: &mut bool) {
        if self.t.adjust[expr.index()] == (Adjust::Lend { mutable: true })
            && self.place_is_local(expr, inner)
        {
            *mutated = true;
        }
        match self.ast.expr(expr).kind {
            ExprKind::Own { kind, place } => {
                if self.place_is_local(place, inner) {
                    match kind {
                        OwnKind::Mv => *moved = true,
                        OwnKind::Mut => *mutated = true,
                        OwnKind::Ref => {}
                    }
                }
                self.scan_expr_usage(place, inner, mutated, moved);
            }
            ExprKind::MethodCall { receiver, args, .. } => {
                if self.place_is_local(receiver, inner) {
                    match self.t.receivers[expr.index()] {
                        Some(OwnKind::Mut) => *mutated = true,
                        Some(OwnKind::Mv) => *moved = true,
                        _ => {}
                    }
                }
                self.scan_expr_usage(receiver, inner, mutated, moved);
                for &a in self.ast.list(args) {
                    self.scan_expr_usage(a, inner, mutated, moved);
                }
            }
            ExprKind::Call { callee, args } => {
                if let Some(Callee::CallFn { kind }) = self.t.callees[expr.index()]
                    && self.place_is_local(callee, inner)
                {
                    match kind {
                        crate::ty::FnKind::FnMut => *mutated = true,
                        crate::ty::FnKind::FnOnce => *moved = true,
                        crate::ty::FnKind::Fn => {}
                    }
                }
                self.scan_expr_usage(callee, inner, mutated, moved);
                for &a in self.ast.list(args) {
                    self.scan_expr_usage(a, inner, mutated, moved);
                }
            }
            ExprKind::Block(b) | ExprKind::Unsafe(b) | ExprKind::Loop(b) => {
                self.scan_block_usage(b, inner, mutated, moved);
            }
            ExprKind::If {
                cond,
                then,
                otherwise,
            } => {
                self.scan_expr_usage(cond, inner, mutated, moved);
                self.scan_block_usage(then, inner, mutated, moved);
                if let Some(o) = otherwise {
                    self.scan_expr_usage(o, inner, mutated, moved);
                }
            }
            ExprKind::While { cond, body } => {
                self.scan_expr_usage(cond, inner, mutated, moved);
                self.scan_block_usage(body, inner, mutated, moved);
            }
            ExprKind::For {
                start, end, body, ..
            } => {
                self.scan_expr_usage(start, inner, mutated, moved);
                self.scan_expr_usage(end, inner, mutated, moved);
                self.scan_block_usage(body, inner, mutated, moved);
            }
            ExprKind::ForEach { iter, body, .. } => {
                self.scan_expr_usage(iter, inner, mutated, moved);
                self.scan_block_usage(body, inner, mutated, moved);
            }
            ExprKind::Match { scrutinee, arms } => {
                self.scan_expr_usage(scrutinee, inner, mutated, moved);
                for arm in self.ast.list(arms) {
                    if let Some(g) = arm.guard {
                        self.scan_expr_usage(g, inner, mutated, moved);
                    }
                    self.scan_expr_usage(arm.body, inner, mutated, moved);
                }
            }
            ExprKind::Ctrl { controls, body } => {
                for c in self.ast.list(controls) {
                    self.scan_expr_usage(c.expr, inner, mutated, moved);
                }
                self.scan_block_usage(body, inner, mutated, moved);
            }
            ExprKind::With { with, body } => {
                self.scan_block_usage(with, inner, mutated, moved);
                self.scan_block_usage(body, inner, mutated, moved);
            }
            ExprKind::Closure { body, .. } => {
                // Propagate nested closure capture usage if it captured `inner`.
                if let Some(nested) = self.t.closures.get(&expr) {
                    for cap in &nested.captures {
                        if cap.outer == inner {
                            match cap.mode {
                                CaptureMode::Move => *moved = true,
                                CaptureMode::Mut => *mutated = true,
                                CaptureMode::Copy | CaptureMode::Ref => {}
                            }
                        }
                    }
                } else {
                    self.scan_expr_usage(body, inner, mutated, moved);
                }
            }
            ExprKind::Adj(e)
            | ExprKind::Try(e)
            | ExprKind::Unary { operand: e, .. }
            | ExprKind::Field { base: e, .. }
            | ExprKind::TupleIndex { base: e, .. } => {
                self.scan_expr_usage(e, inner, mutated, moved);
            }
            ExprKind::BraTest { operand, parts, .. } => {
                if self.place_is_local(operand, inner) {
                    *moved = true;
                }
                self.scan_expr_usage(operand, inner, mutated, moved);
                for &p in self.ast.list(parts) {
                    if let noev_syntax::ast::KetPart::Value(e) = p {
                        self.scan_expr_usage(e, inner, mutated, moved);
                    }
                }
            }
            ExprKind::PrepTest { prep, operand } => {
                if self.place_is_local(operand, inner) {
                    *moved = true;
                }
                self.scan_expr_usage(prep, inner, mutated, moved);
                self.scan_expr_usage(operand, inner, mutated, moved);
            }
            ExprKind::Str(parts) => {
                for p in self.ast.list(parts) {
                    if let noev_syntax::ast::StrPart::Value { expr, .. } = *p {
                        self.scan_expr_usage(expr, inner, mutated, moved);
                    }
                }
            }
            ExprKind::Binary { lhs, rhs, .. } => {
                self.scan_expr_usage(lhs, inner, mutated, moved);
                self.scan_expr_usage(rhs, inner, mutated, moved);
            }
            ExprKind::Index { base, index } => {
                self.scan_expr_usage(base, inner, mutated, moved);
                self.scan_expr_usage(index, inner, mutated, moved);
            }
            ExprKind::Array(elems) | ExprKind::Tuple(elems) => {
                for &e in self.ast.list(elems) {
                    self.scan_expr_usage(e, inner, mutated, moved);
                }
            }
            ExprKind::ArrayRepeat { value, count } => {
                self.scan_expr_usage(value, inner, mutated, moved);
                self.scan_expr_usage(count, inner, mutated, moved);
            }
            ExprKind::StructLit { fields, .. } => {
                for f in self.ast.list(fields) {
                    if let Some(v) = f.value {
                        self.scan_expr_usage(v, inner, mutated, moved);
                    }
                }
            }
            ExprKind::Sample { shots, body } => {
                self.scan_expr_usage(shots, inner, mutated, moved);
                self.scan_block_usage(body, inner, mutated, moved);
            }
            _ => {}
        }
    }

    /// Resolves a call `callee(args)` where `callee_ty` is a closure struct or a type
    /// parameter bounded by `Fn`, `FnMut`, or `FnOnce`.
    fn call_fn_value(
        &mut self,
        id: ExprId,
        callee_ty: Ty,
        args: &[ExprId],
        span: Span,
    ) -> Option<Ty> {
        let base = self.t.types.deref(callee_ty);
        // Case 1: concrete closure struct.
        if let Some(s) = self.struct_of(base) {
            let template = self.t.types.structs[s.index()].template.unwrap_or(s);
            if let Some(&cid) = self.t.closure_by_struct.get(&template) {
                let info = self.t.closures[&cid].clone();
                let from = self.t.types.structs[template.index()].args.clone();
                let to = self.t.types.structs[s.index()].args.clone();
                let params: Vec<Ty> = if !from.is_empty() && from != to {
                    info.param_tys
                        .iter()
                        .map(|&t| self.t.types.subst(t, &from, &to))
                        .collect()
                } else {
                    info.param_tys.clone()
                };
                let ret = if !from.is_empty() && from != to {
                    self.t.types.subst(info.ret, &from, &to)
                } else {
                    info.ret
                };
                let recv = match info.kind {
                    crate::ty::FnKind::Fn => OwnKind::Ref,
                    crate::ty::FnKind::FnMut => OwnKind::Mut,
                    crate::ty::FnKind::FnOnce => OwnKind::Mv,
                };
                let sig = Sig {
                    receiver: None,
                    params,
                    ret,
                    is_unsafe: false,
                    reversible: Reversible::No,
                };
                self.t.callees[id.index()] = Some(Callee::CallFn { kind: info.kind });
                self.t.receivers[id.index()] = Some(recv);
                return Some(self.check_args(&sig, None, args, span));
            }
        }
        // Case 2: type parameter bounded by `Fn`, `FnMut`, or `FnOnce`.
        if self.t.types.as_param(base).is_some()
            && let Some(bounds) = self.param_bounds.get(&base).cloned()
        {
            // Pick the strongest available function-trait bound (`Fn` > `FnMut` > `FnOnce`).
            let mut best: Option<(crate::ty::FnKind, TraitId, Vec<Ty>)> = None;
            for (tid, bargs) in bounds {
                if let Some(k) = self.t.types.fn_trait_kind(tid.0)
                    && best.as_ref().is_none_or(|(bk, ..)| k > *bk)
                {
                    best = Some((k, tid, bargs));
                }
            }
            if let Some((kind, tid, bargs)) = best
                && let [args_tuple] = bargs.as_slice()
            {
                let params: Vec<Ty> = match self.t.types.kind(*args_tuple).clone() {
                    TyKind::Unit => Vec::new(),
                    TyKind::Tuple(elems) => elems.into_vec(),
                    _ => return None,
                };
                let ret = self
                    .param_assoc
                    .iter()
                    .find(|((p, t, a, n), _)| {
                        *p == base && *t == tid && *a == bargs && self.name(*n) == "Output"
                    })
                    .map(|(_, &ty)| ty)
                    .unwrap_or(Ty::UNIT);
                let recv = match kind {
                    crate::ty::FnKind::Fn => OwnKind::Ref,
                    crate::ty::FnKind::FnMut => OwnKind::Mut,
                    crate::ty::FnKind::FnOnce => OwnKind::Mv,
                };
                let sig = Sig {
                    receiver: None,
                    params,
                    ret,
                    is_unsafe: false,
                    reversible: Reversible::No,
                };
                self.t.callees[id.index()] = Some(Callee::CallFn { kind });
                self.t.receivers[id.index()] = Some(recv);
                return Some(self.check_args(&sig, None, args, span));
            }
        }
        None
    }
}

/// In-place builders, for adding to a diagnostic after it has been pushed.
trait DiagnosticExt {
    fn with_label_mut(&mut self, span: Span, message: impl Into<String>) -> &mut Self;
}

impl DiagnosticExt for Diagnostic {
    fn with_label_mut(&mut self, span: Span, message: impl Into<String>) -> &mut Self {
        self.labels.push((span, message.into()));
        self
    }
}

mod coverage;

#[cfg(test)]
mod generics;
#[cfg(test)]
mod modules;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod traits;

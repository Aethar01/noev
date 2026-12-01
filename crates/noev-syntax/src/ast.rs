//! The syntax tree.
//!
//! Nodes live in flat arrays inside [`Ast`] and refer to each other by `u32` ids. Children of
//! variable length are contiguous runs ([`List`]) in shared pools, so building a tree
//! allocates only when an array grows, never per node.

use std::fmt;
use std::marker::PhantomData;
use std::num::NonZeroU32;

use crate::span::Span;
use crate::symbol::{Interner, Symbol};

macro_rules! ids {
    ($($(#[$doc:meta])* $name:ident;)*) => {$(
        $(#[$doc])*
        ///
        /// Stored as index + 1 so that `Option` of an id is still 4 bytes.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(NonZeroU32);

        impl $name {
            pub(crate) fn new(index: usize) -> Self {
                let raw = u32::try_from(index + 1).expect("fewer than 2³² nodes");
                Self(NonZeroU32::new(raw).expect("index + 1 is not zero"))
            }

            /// The node's position in its array.
            pub fn index(self) -> usize {
                self.0.get() as usize - 1
            }

            /// The id of the node at `index` in its array.
            pub fn from_index(index: usize) -> Self {
                Self::new(index)
            }
        }
    )*};
}

ids! {
    /// An expression.
    ExprId;
    /// A statement.
    StmtId;
    /// A block.
    BlockId;
    /// A type annotation.
    TypeId;
    /// A pattern.
    PatId;
    /// A top-level item.
    ItemId;
    /// A function or method.
    FnId;
    /// A module.
    ModuleId;
    /// A package.
    PackageId;
}

/// A module: one file of a package, or a directory of them (`spec/modules.md` §1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Module {
    /// Its name: the file's or directory's, or the package's for its root module.
    pub name: Symbol,
    /// The module it is in; `None` for a package's root module.
    pub parent: Option<ModuleId>,
    /// The package it belongs to.
    pub package: PackageId,
    /// Its items, in order.
    pub items: List<ItemId>,
}

/// A package: the main one, or a dependency (`spec/modules.md` §7).
#[derive(Clone, Debug, PartialEq)]
pub struct Package {
    /// Its name.
    pub name: Symbol,
    /// Its root module.
    pub root: ModuleId,
    /// The packages it depends on, by the name it uses for each.
    pub deps: Vec<(Symbol, PackageId)>,
}

/// A contiguous run of `T` in one of the [`Ast`]'s pools.
pub struct List<T> {
    start: u32,
    len: u32,
    _marker: PhantomData<T>,
}

impl<T> List<T> {
    /// The empty list.
    pub const EMPTY: Self = List {
        start: 0,
        len: 0,
        _marker: PhantomData,
    };

    /// How many elements there are.
    pub fn len(self) -> usize {
        self.len as usize
    }

    /// Whether there are no elements.
    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

impl<T> Clone for List<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for List<T> {}

impl<T> PartialEq for List<T> {
    fn eq(&self, other: &Self) -> bool {
        (self.start, self.len) == (other.start, other.len)
    }
}

impl<T> fmt::Debug for List<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "List({}..{})", self.start, self.start + self.len)
    }
}

/// A pool of list elements, plus a scratch stack used while a list is being built.
///
/// Lists nest (a call argument can contain another call), so elements are pushed onto the
/// scratch stack and moved into the pool in one piece when their list is finished. Nested
/// lists finish first, so each list's elements are contiguous on the stack.
#[derive(Debug)]
pub struct Pool<T> {
    items: Vec<T>,
    scratch: Vec<T>,
}

impl<T> Default for Pool<T> {
    fn default() -> Self {
        Pool {
            items: Vec::new(),
            scratch: Vec::new(),
        }
    }
}

impl<T: Copy> Pool<T> {
    pub(crate) fn mark(&self) -> usize {
        self.scratch.len()
    }

    pub(crate) fn push(&mut self, item: T) {
        self.scratch.push(item);
    }

    pub(crate) fn finish(&mut self, mark: usize) -> List<T> {
        let start = self.items.len();
        self.items.extend(self.scratch.drain(mark..));
        List {
            start: u32::try_from(start).expect("fewer than 2³² list elements"),
            len: u32::try_from(self.items.len() - start).expect("fewer than 2³² list elements"),
            _marker: PhantomData,
        }
    }

    fn get(&self, list: List<T>) -> &[T] {
        &self.items[list.start as usize..(list.start + list.len) as usize]
    }
}

/// Element types stored in an [`Ast`] pool.
pub trait Pooled: Copy + Sized {
    #[doc(hidden)]
    fn pool(ast: &Ast) -> &Pool<Self>;
    #[doc(hidden)]
    fn pool_mut(ast: &mut Ast) -> &mut Pool<Self>;
}

macro_rules! pools {
    ($($field:ident: $ty:ty,)*) => {
        /// Pools for every list element type.
        #[derive(Debug, Default)]
        pub struct Pools {
            $($field: Pool<$ty>,)*
        }

        $(impl Pooled for $ty {
            fn pool(ast: &Ast) -> &Pool<Self> {
                &ast.pools.$field
            }
            fn pool_mut(ast: &mut Ast) -> &mut Pool<Self> {
                &mut ast.pools.$field
            }
        })*
    };
}

pools! {
    exprs: ExprId,
    stmts: StmtId,
    types: TypeId,
    pats: PatId,
    items: ItemId,
    fns: FnId,
    symbols: Symbol,
    params: Param,
    fields: FieldDecl,
    field_inits: FieldInit,
    type_aliases: TypeAlias,
    str_parts: StrPart,
    variants: VariantDecl,
    arms: Arm,
    field_pats: FieldPat,
    ket_parts: KetPart,
    imports: Import,
    generic_params: GenericParam,
    bounds: Bound,
    bound_args: BoundArg,
    where_preds: WherePred,
    assoc_types: AssocType,
    borrow_places: BorrowPlace,
    ctrl_controls: CtrlControl,
    closure_params: ClosureParam,
}

/// The variants of `Option` and `Result`, named without their enum: alone, each is a path
/// (`ExprKind::Path`), never a variable (`spec/grammar.md` §2).
pub const BARE_VARIANTS: [&str; 4] = ["Some", "None", "Ok", "Err"];

/// Names the standard library declares, interned in every file: the enum `Basis` and its
/// variants and `State` and its (`spec/std.md` §2), and `Option` and `Result` and theirs
/// (`spec/types.md` §2).
pub const STD_NAMES: [&str; 17] = [
    "Basis", "X", "Y", "Z", "Option", "Result", "Some", "None", "Ok", "Err", "State", "Zero",
    "One", "Plus", "Minus", "PlusI", "MinusI",
];

/// The modules of the standard library's package, `std`, whose items are built in
/// (`spec/modules.md` §6). What is in the prelude is in no module of its own yet.
pub const STD_MODULES: [&str; 8] = [
    "debug",
    "env",
    "fourier",
    "fs",
    "io",
    "net",
    "observables",
    "state",
];

/// The standard library's `std::ops` module (`spec/types.md` §6), parsed when a program names
/// `ops`: the traits behind `+`, `-`, `*`, `/` and `%`, and their compound assignments, on
/// a program's own types.
const STD_OPS: &str = "
pub trait Add<Rhs = Self> {
    type Output
    fn add(mv self, rhs: Rhs) -> Self::Output
}
pub trait Sub<Rhs = Self> {
    type Output
    fn sub(mv self, rhs: Rhs) -> Self::Output
}
pub trait Mul<Rhs = Self> {
    type Output
    fn mul(mv self, rhs: Rhs) -> Self::Output
}
pub trait Div<Rhs = Self> {
    type Output
    fn div(mv self, rhs: Rhs) -> Self::Output
}
pub trait Rem<Rhs = Self> {
    type Output
    fn rem(mv self, rhs: Rhs) -> Self::Output
}
pub trait BitAnd<Rhs = Self> {
    type Output
    fn bitand(mv self, rhs: Rhs) -> Self::Output
}
pub trait BitOr<Rhs = Self> {
    type Output
    fn bitor(mv self, rhs: Rhs) -> Self::Output
}
pub trait BitXor<Rhs = Self> {
    type Output
    fn bitxor(mv self, rhs: Rhs) -> Self::Output
}
pub trait Shl<Rhs = Self> {
    type Output
    fn shl(mv self, rhs: Rhs) -> Self::Output
}
pub trait Shr<Rhs = Self> {
    type Output
    fn shr(mv self, rhs: Rhs) -> Self::Output
}
pub trait Neg {
    type Output
    fn neg(mv self) -> Self::Output
}
pub trait BitNot {
    type Output
    fn bitnot(mv self) -> Self::Output
}
pub trait AddAssign<Rhs = Self> {
    fn add_assign(mut self, rhs: Rhs)
}
pub trait SubAssign<Rhs = Self> {
    fn sub_assign(mut self, rhs: Rhs)
}
pub trait MulAssign<Rhs = Self> {
    fn mul_assign(mut self, rhs: Rhs)
}
pub trait DivAssign<Rhs = Self> {
    fn div_assign(mut self, rhs: Rhs)
}
pub trait RemAssign<Rhs = Self> {
    fn rem_assign(mut self, rhs: Rhs)
}
pub trait BitAndAssign<Rhs = Self> {
    fn bitand_assign(mut self, rhs: Rhs)
}
pub trait BitOrAssign<Rhs = Self> {
    fn bitor_assign(mut self, rhs: Rhs)
}
pub trait BitXorAssign<Rhs = Self> {
    fn bitxor_assign(mut self, rhs: Rhs)
}
pub trait ShlAssign<Rhs = Self> {
    fn shl_assign(mut self, rhs: Rhs)
}
pub trait ShrAssign<Rhs = Self> {
    fn shr_assign(mut self, rhs: Rhs)
}
";

/// The standard library's `std::backend` module (`spec/runtime.md` §3, §5), parsed when a
/// program names `backend`: the `Backend` trait, `Target`, `Circuit`, and related classical
/// types for writing quantum backends in Noev.
const STD_BACKEND: &str = "
pub enum Level {
    Circuit,
    Gate,
    Both,
}

pub struct Capabilities {
    pub read_state: Bool
    pub check_release: Bool
    pub exact_expectations: Bool
    pub sample_state: Bool
    pub foreign_while_live: Bool
}

pub struct Target {
    pub name: String
    pub level: Level
    pub qubits: Int
    pub gates: Vec<String>
    pub coupling: Vec<(Int, Int)>
    pub capabilities: Capabilities
}

pub enum GateKind {
    X,
    Y,
    Z,
    H,
    S,
    T,
    Rx,
    Ry,
    Rz,
    P,
    U,
    Swap,
    Unitary,
}

pub struct Op {
    pub gate: GateKind
    pub adjoint: Bool
    pub params: Vec<Float>
    pub controls: Vec<Int>
    pub targets: Vec<Int>
}

pub enum Instruction {
    Gate(Op),
    Measure { qubit: Int, clbit: Int },
    Reset(Int),
    Qasm(String),
}

pub struct Circuit {
    pub qubits: Int
    pub clbits: Int
    pub instructions: Vec<Instruction>
}

pub struct ShotCount {
    pub bits: u64
    pub count: Int
}

pub struct Shots {
    pub counts: Vec<ShotCount>
}

pub struct BackendError {
    pub message: String
}

pub trait Backend {
    fn target(ref self) -> Target
    fn run(mut self, circuit: ref Circuit, shots: Int) -> Result<Shots, BackendError>
}
";

/// The prelude's function traits (`spec/types.md` §6): `FnOnce`, `FnMut`, `Fn`.
const STD_FN: &str = "
pub trait FnOnce<Args> {
    type Output
}
pub trait FnMut<Args> {
    type Output
}
pub trait Fn<Args> {
    type Output
}
";

/// The standard library's `std::quantum` module (`spec/std.md` §7): standard quantum
/// interfaces (`Oracle`, `Ansatz`, `Hamiltonian`) and generic reversible algorithms.
const STD_QUANTUM: &str = "
pub trait Oracle<const N: Int> {
    rev fn apply(ref self, r: mut [Qubit; N])
}

pub trait Ansatz<const N: Int, const P: Int> {
    rev fn prepare(ref self, params: [Float; P], r: mut [Qubit; N])
}

pub trait Hamiltonian {
    fn observable(ref self) -> Observable
}

pub fn prepare_ansatz<const N: Int, const P: Int, A: Ansatz<N, P>>(
    ansatz: ref A,
    params: [Float; P],
) -> [Qubit; N] {
    let mut r = [|0>; N]
    ansatz.prepare(params, mut r)
    mv r
}

pub fn vqe_energy<const N: Int, const P: Int, A: Ansatz<N, P>, H: Hamiltonian>(
    ansatz: ref A,
    params: [Float; P],
    h: ref H,
) -> Float {
    let obs = h.observable()
    <prepare_ansatz::<N, P, A>(ansatz, params)| obs |prepare_ansatz::<N, P, A>(ansatz, params)>
}

pub fn uniform<const N: Int>() -> [Qubit; N] {
    let mut r = [|0>; N]
    for i in 0..N {
        r[i].h()
    }
    mv r
}

pub rev fn qft<const N: Int>(r: mut [Qubit; N]) {
    for i in 0..N {
        r[i].h()
        for j in i + 1..N {
            ctrl r[j] {
                r[i].p(Float::PI / Float(1 << (j - i)))
            }
        }
    }
}

pub rev fn iqft<const N: Int>(r: mut [Qubit; N]) {
    adj qft(r)
}

pub rev fn phase_all_ones<const N: Int>(r: mut [Qubit; N]) {
    if N == 1 {
        r[0].z()
    } else if N >= 2 {
        with {
            let scratch = [|0>; N]
            ctrl r[1] {
                scratch[1].x()
            }
            for i in 2..N {
                ctrl scratch[i - 1], r[i] {
                    scratch[i].x()
                }
            }
        } do {
            ctrl scratch[N - 1] {
                r[0].z()
            }
        }
    }
}

pub rev fn phase_oracle<const N: Int>(r: mut [Qubit; N], target: [Bit; N]) {
    for i in 0..N {
        if target[i] == 0 {
            r[i].x()
        }
    }
    phase_all_ones(mut r)
    for i in 0..N {
        if target[i] == 0 {
            r[i].x()
        }
    }
}

pub rev fn grover_diffuse<const N: Int>(r: mut [Qubit; N]) {
    for i in 0..N {
        r[i].h()
        r[i].x()
    }
    phase_all_ones(mut r)
    for i in 0..N {
        r[i].x()
        r[i].h()
    }
}

pub fn grover_search<const N: Int, O: Oracle<N>>(oracle: ref O, iterations: Int) -> [Bit; N] {
    let mut r = uniform::<N>()
    for _ in 0..iterations {
        oracle.apply(mut r)
        grover_diffuse(mut r)
    }
    (mv r).measure()
}

pub struct QInt<const N: Int> {
    pub qubits: [Qubit; N],

    pub fn zero() -> QInt<N> {
        QInt { qubits: [|0>; N] }
    }

    pub fn from_int(value: Int) -> QInt<N> {
        let mut qs = [|0>; N]
        for i in 0..N {
            if ((value >> (N - 1 - i)) & 1) == 1 {
                qs[i].x()
            }
        }
        QInt { qubits: mv qs }
    }

    pub rev fn add_const(mut self, k: Int) {
        qft(mut self.qubits)
        for i in 0..N {
            self.qubits[i].p(Float::TAU * Float(k) / Float(1 << (N - i)))
        }
        adj qft(mut self.qubits)
    }

    pub fn measure(mv self) -> Int {
        let bits = (mv self.qubits).measure()
        let mut acc = 0
        for i in 0..N {
            acc = acc * 2 + (if bits[i] == 1 { 1 } else { 0 })
        }
        acc
    }
}
";

/// The standard library's `std::testing` module (`spec/std.md` §8): numerical and
/// global-phase-invariant quantum assertion helpers.
const STD_TESTING: &str = "
pub fn assert_approx(actual: Float, expected: Float, eps: Float) {
    let diff = (actual - expected).abs()
    assert diff <= eps, \"assert_approx failed: actual={actual}, expected={expected}, diff={diff} > eps={eps}\"
}

pub fn assert_complex_approx(actual: Complex, expected: Complex, eps: Float) {
    let diff = (actual - expected).abs()
    assert diff <= eps, \"assert_complex_approx failed: actual={actual}, expected={expected}, diff={diff} > eps={eps}\"
}

pub fn assert_state_close<const N: Int>(actual: [Complex; N], expected: [Complex; N], eps: Float) {
    let mut pivot = 0
    let mut max_mag = -1.0
    for i in 0..N {
        let mag = expected[i].abs()
        if mag > max_mag {
            max_mag = mag
            pivot = i
        }
    }
    let phase = if max_mag > eps and actual[pivot].abs() > 1e-15 {
        Complex::polar(1.0, expected[pivot].arg() - actual[pivot].arg())
    } else {
        Complex(1.0)
    }
    for i in 0..N {
        let diff = (actual[i] * phase - expected[i]).abs()
        assert diff <= eps, \"assert_state_close failed at index {i}: diff={diff} > eps={eps}\"
    }
}

pub fn assert_unitary_close<const N: Int>(
    actual: [[Complex; N]; N],
    expected: [[Complex; N]; N],
    eps: Float,
) {
    let mut pivot_r = 0
    let mut pivot_c = 0
    let mut max_mag = -1.0
    for r in 0..N {
        for c in 0..N {
            let mag = expected[r][c].abs()
            if mag > max_mag {
                max_mag = mag
                pivot_r = r
                pivot_c = c
            }
        }
    }
    let phase = if max_mag > eps and actual[pivot_r][pivot_c].abs() > 1e-15 {
        Complex::polar(
            1.0,
            expected[pivot_r][pivot_c].arg() - actual[pivot_r][pivot_c].arg(),
        )
    } else {
        Complex(1.0)
    }
    for r in 0..N {
        for c in 0..N {
            let diff = (actual[r][c] * phase - expected[r][c]).abs()
            assert diff <= eps, \"assert_unitary_close failed at ({r}, {c}): diff={diff} > eps={eps}\"
        }
    }
}
";

/// The standard library's `std::iter` module (`spec/std.md` §6): the `Iterator` trait.
const STD_ITER: &str = "
pub trait Iterator {
    type Item
    fn next(mut self) -> Option<Self::Item>
}
";

/// The standard library's `std::collections` module (`spec/std.md` §6): affine `Map<K, V>`
/// and `Set<T>` backed by `Vec`.
const STD_COLLECTIONS: &str = "
use std::cmp::Eq

pub struct Map<K: Copy + Eq, V: Copy> {
    keys: Vec<K>,
    vals: Vec<V>,

    pub fn new() -> Map<K, V> {
        Map {
            keys: Vec::<K>::new(),
            vals: Vec::<V>::new(),
        }
    }

    pub fn len(ref self) -> Int {
        self.keys.len()
    }

    pub fn is_empty(ref self) -> Bool {
        self.keys.is_empty()
    }

    pub fn contains_key(ref self, key: K) -> Bool {
        let n = self.keys.len()
        for i in 0..n {
            if self.keys[i] == key {
                return true
            }
        }
        false
    }

    pub fn get(ref self, key: K) -> Option<V> {
        let n = self.keys.len()
        for i in 0..n {
            if self.keys[i] == key {
                return Some(self.vals[i])
            }
        }
        None
    }

    pub fn insert(mut self, key: K, value: V) -> Option<V> {
        let n = self.keys.len()
        for i in 0..n {
            if self.keys[i] == key {
                let prev = self.vals[i]
                self.vals[i] = value
                return Some(prev)
            }
        }
        self.keys.push(key)
        self.vals.push(value)
        None
    }

    pub fn remove(mut self, key: K) -> Option<V> {
        let n = self.keys.len()
        for i in 0..n {
            if self.keys[i] == key {
                let prev = self.vals[i]
                let last = n - 1
                if i < last {
                    self.keys[i] = self.keys[last]
                    self.vals[i] = self.vals[last]
                }
                let _ = self.keys.pop()
                let _ = self.vals.pop()
                return Some(prev)
            }
        }
        None
    }

    pub fn clear(mut self) {
        self.keys.clear()
        self.vals.clear()
    }

    pub fn keys(ref self) -> Vec<K> {
        self.keys.clone()
    }

    pub fn values(ref self) -> Vec<V> {
        self.vals.clone()
    }

    pub fn clone(ref self) -> Map<K, V> {
        Map {
            keys: self.keys.clone(),
            vals: self.vals.clone(),
        }
    }
}

pub struct Set<T: Copy + Eq> {
    items: Vec<T>,

    pub fn new() -> Set<T> {
        Set {
            items: Vec::<T>::new(),
        }
    }

    pub fn len(ref self) -> Int {
        self.items.len()
    }

    pub fn is_empty(ref self) -> Bool {
        self.items.is_empty()
    }

    pub fn contains(ref self, value: T) -> Bool {
        let n = self.items.len()
        for i in 0..n {
            if self.items[i] == value {
                return true
            }
        }
        false
    }

    pub fn insert(mut self, value: T) -> Bool {
        if self.contains(value) {
            return false
        }
        self.items.push(value)
        true
    }

    pub fn remove(mut self, value: T) -> Bool {
        let n = self.items.len()
        for i in 0..n {
            if self.items[i] == value {
                let last = n - 1
                if i < last {
                    self.items[i] = self.items[last]
                }
                let _ = self.items.pop()
                return true
            }
        }
        false
    }

    pub fn clear(mut self) {
        self.items.clear()
    }

    pub fn to_vec(ref self) -> Vec<T> {
        self.items.clone()
    }

    pub fn clone(ref self) -> Set<T> {
        Set {
            items: self.items.clone(),
        }
    }
}
";

/// The standard library's `std::convert` module (`spec/types.md` §4, §6), parsed when a
/// program names `convert` or `From`: lossless conversions via `From<T>`.
const STD_CONVERT: &str = "
pub trait From<T> {
    fn from(value: T) -> Self
}
";

/// The standard library's `std::cmp` module (`spec/types.md` §6), parsed when a program names
/// `cmp`: the traits behind `==`, `!=`, `<`, `<=`, `>` and `>=` on a program's own types.
const STD_CMP: &str = "
pub trait Eq<Rhs = Self> {
    fn eq(ref self, rhs: ref Rhs) -> Bool
    fn ne(ref self, rhs: ref Rhs) -> Bool { not self.eq(rhs) }
}
pub trait Ord<Rhs = Self> {
    fn lt(ref self, rhs: ref Rhs) -> Bool
    fn le(ref self, rhs: ref Rhs) -> Bool
    fn gt(ref self, rhs: ref Rhs) -> Bool { not self.le(rhs) }
    fn ge(ref self, rhs: ref Rhs) -> Bool { not self.lt(rhs) }
}
";

/// A parsed package and its dependencies: every module of each, in one syntax tree.
#[derive(Debug, Default)]
pub struct Ast {
    /// Every module's top-level items, in order, module by module.
    pub root: List<ItemId>,
    /// Identifier names.
    pub symbols: Interner,
    /// Every module. Each package's root comes before its other modules.
    modules: Vec<Module>,
    /// Every package; the first is the one being compiled.
    packages: Vec<Package>,
    /// The standard library's package, added with [`Ast::collect_root`] when it is used.
    std: Option<PackageId>,
    /// The type and size arguments a path is given with `::<…>`, by the path's expression.
    path_args: crate::FxHashMap<ExprId, List<TypeId>>,
    exprs: Vec<Expr>,
    stmts: Vec<Stmt>,
    blocks: Vec<Block>,
    types: Vec<TypeExpr>,
    pats: Vec<Pat>,
    items: Vec<Item>,
    fns: Vec<FnDecl>,
    pools: Pools,
}

impl<T> Default for List<T> {
    fn default() -> Self {
        List::EMPTY
    }
}

macro_rules! arena {
    ($($push:ident, $get:ident, $all:ident: $id:ident => $node:ident in $field:ident;)*) => {
        impl Ast {
            $(
                pub(crate) fn $push(&mut self, node: $node) -> $id {
                    self.$field.push(node);
                    $id::new(self.$field.len() - 1)
                }

                /// The node with this id.
                pub fn $get(&self, id: $id) -> &$node {
                    &self.$field[id.index()]
                }

                /// Every node of this kind, in the order they were created.
                pub fn $all(&self) -> &[$node] {
                    &self.$field
                }
            )*
        }
    };
}

impl Ast {
    pub(crate) fn function_mut(&mut self, id: FnId) -> &mut FnDecl {
        &mut self.fns[id.index()]
    }
}

arena! {
    push_expr, expr, all_exprs: ExprId => Expr in exprs;
    push_stmt, stmt, all_stmts: StmtId => Stmt in stmts;
    push_block, block, all_blocks: BlockId => Block in blocks;
    push_type, ty, all_types: TypeId => TypeExpr in types;
    push_pat, pat, all_pats: PatId => Pat in pats;
    push_item, item, all_items: ItemId => Item in items;
    push_fn, function, all_fns: FnId => FnDecl in fns;
}

impl Ast {
    /// The elements of `list`.
    pub fn list<T: Pooled>(&self, list: List<T>) -> &[T] {
        T::pool(self).get(list)
    }

    pub(crate) fn mark<T: Pooled>(&self) -> usize {
        T::pool(self).mark()
    }

    pub(crate) fn push_to<T: Pooled>(&mut self, item: T) {
        T::pool_mut(self).push(item);
    }

    pub(crate) fn finish<T: Pooled>(&mut self, mark: usize) -> List<T> {
        T::pool_mut(self).finish(mark)
    }

    /// The text of `symbol`.
    pub fn name(&self, symbol: Symbol) -> &str {
        self.symbols.name(symbol)
    }

    /// An empty syntax tree, with the standard library's names interned, so its types can be
    /// named in messages even when a program never mentions them.
    pub fn new() -> Self {
        let mut ast = Ast::default();
        for name in STD_NAMES {
            ast.symbols.intern(name);
        }
        ast
    }

    /// Adds a package named `name`, with an empty root module, and returns it.
    pub fn add_package(&mut self, name: &str) -> PackageId {
        let id = PackageId::new(self.packages.len());
        let name = self.symbols.intern(name);
        let root = ModuleId::new(self.modules.len());
        self.modules.push(Module {
            name,
            parent: None,
            package: id,
            items: List::EMPTY,
        });
        self.packages.push(Package {
            name,
            root,
            deps: Vec::new(),
        });
        id
    }

    /// Adds an empty module named `name` inside `parent`, and returns it.
    pub fn add_module(&mut self, parent: ModuleId, name: &str) -> ModuleId {
        let id = ModuleId::new(self.modules.len());
        let name = self.symbols.intern(name);
        let package = self.module(parent).package;
        self.modules.push(Module {
            name,
            parent: Some(parent),
            package,
            items: List::EMPTY,
        });
        id
    }

    /// Records that `package` depends on `dep`, which it calls `name`.
    pub fn add_dependency(&mut self, package: PackageId, name: &str, dep: PackageId) {
        let name = self.symbols.intern(name);
        self.packages[package.index()].deps.push((name, dep));
    }

    /// The type and size arguments the path `expr` is given with `::<…>`, if any.
    pub fn path_args(&self, expr: ExprId) -> List<TypeId> {
        self.path_args.get(&expr).copied().unwrap_or_default()
    }

    /// Every path given arguments with `::<…>`, with its arguments.
    pub fn all_path_args(&self) -> impl Iterator<Item = (ExprId, List<TypeId>)> + '_ {
        self.path_args.iter().map(|(&e, &a)| (e, a))
    }

    pub(crate) fn set_path_args(&mut self, expr: ExprId, args: List<TypeId>) {
        self.path_args.insert(expr, args);
    }

    /// The module with this id.
    pub fn module(&self, id: ModuleId) -> &Module {
        &self.modules[id.index()]
    }

    /// Every module.
    pub fn modules(&self) -> &[Module] {
        &self.modules
    }

    /// The package with this id.
    pub fn package(&self, id: PackageId) -> &Package {
        &self.packages[id.index()]
    }

    /// Every package; the first is the one being compiled.
    pub fn packages(&self) -> &[Package] {
        &self.packages
    }

    /// The module's path from its package's root, such as `circuits::ladder`; empty for a
    /// root module.
    pub fn module_path(&self, id: ModuleId) -> String {
        let mut names = Vec::new();
        let mut module = self.module(id);
        while let Some(parent) = module.parent {
            names.push(self.name(module.name));
            module = self.module(parent);
        }
        names.reverse();
        names.join("::")
    }

    /// The standard library's package, once [`Ast::collect_root`] has added it.
    pub fn std_package(&self) -> Option<PackageId> {
        self.std
    }

    /// Makes [`Ast::root`] every module's items, after the modules are parsed, and adds the
    /// standard library's package, whose modules have no items of their own, if any module
    /// names `std`: none can reach it otherwise. Its `Measure` trait is added when a module
    /// names it, or when a generic function may infer it as a bound by calling `measure`
    /// (`spec/types.md` §6).
    pub fn collect_root(&mut self) {
        let named = |text| self.symbols.get(text).is_some();
        let generic = self.all_fns().iter().any(|f| !f.generics.is_empty());
        let measure = named("Measure") || (generic && named("measure"));
        let ops = named("ops");
        let collections = named("collections") || named("Map") || named("Set");
        let cmp = named("cmp") || collections;
        let convert = named("convert") || named("From");
        let iter_mod = named("iter") || named("Iterator");
        let fn_traits = named("Fn")
            || named("FnMut")
            || named("FnOnce")
            || self
                .exprs
                .iter()
                .any(|e| matches!(e.kind, ExprKind::Closure { .. }));
        let backend = named("backend");
        let quantum = named("quantum");
        let testing = named("testing")
            || named("assert_approx")
            || named("assert_complex_approx")
            || named("assert_state_close")
            || named("assert_unitary_close");
        if self.std.is_none()
            && (named("std")
                || measure
                || convert
                || fn_traits
                || iter_mod
                || collections
                || quantum
                || testing)
        {
            let std = self.add_package("std");
            let root = self.package(std).root;
            for name in STD_MODULES {
                self.add_module(root, name);
            }
            if ops {
                let module = self.add_module(root, "ops");
                self.std_module(module, STD_OPS);
            }
            if cmp {
                let module = self.add_module(root, "cmp");
                self.std_module(module, STD_CMP);
            }
            if convert {
                let module = self.add_module(root, "convert");
                self.std_module(module, STD_CONVERT);
            }
            if iter_mod {
                let module = self.add_module(root, "iter");
                self.std_module(module, STD_ITER);
            }
            if collections {
                let module = self.add_module(root, "collections");
                self.std_module(module, STD_COLLECTIONS);
            }
            if quantum {
                let module = self.add_module(root, "quantum");
                self.std_module(module, STD_QUANTUM);
            }
            if testing {
                let module = self.add_module(root, "testing");
                self.std_module(module, STD_TESTING);
            }
            if backend {
                let module = self.add_module(root, "backend");
                self.std_module(module, STD_BACKEND);
            }
            if fn_traits {
                self.std_module(root, STD_FN);
            }
            if measure {
                let item = self.measure_trait();
                let existing = self.list(self.module(root).items).to_vec();
                let mark = self.mark::<ItemId>();
                for i in existing {
                    self.push_to(i);
                }
                self.push_to(item);
                let items = self.finish(mark);
                self.set_items(root, items);
            }
            self.std = Some(std);
        }
        let mark = self.mark::<ItemId>();
        for index in 0..self.modules.len() {
            let items = self.modules[index].items;
            for i in 0..items.len() {
                let item = self.list(items)[i];
                self.push_to(item);
            }
        }
        self.root = self.finish(mark);
    }

    /// Parses `source`, part of the standard library, as `module`'s items. It has no file of
    /// its own, so its spans are made empty, as built-in parts' are, and notes on it show
    /// nothing.
    fn std_module(&mut self, module: ModuleId, source: &str) {
        let (items, fns, types) = (self.items.len(), self.fns.len(), self.types.len());
        let (blocks, stmts, exprs) = (self.blocks.len(), self.stmts.len(), self.exprs.len());
        let params = self.pools.params.items.len();
        let generic_params = self.pools.generic_params.items.len();
        let bounds = self.pools.bounds.items.len();
        let diagnostics = crate::parser::parse_module(self, module, source, 0);
        debug_assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let none = Span::default();
        for item in &mut self.items[items..] {
            item.span = none;
            if let ItemKind::Trait { name_span, .. } = &mut item.kind {
                *name_span = none;
            }
        }
        for f in &mut self.fns[fns..] {
            f.span = none;
            f.name_span = none;
            if let Some(r) = &mut f.receiver {
                r.span = none;
            }
        }
        for t in &mut self.types[types..] {
            t.span = none;
        }
        for b in &mut self.blocks[blocks..] {
            b.span = none;
        }
        for s in &mut self.stmts[stmts..] {
            s.span = none;
        }
        for e in &mut self.exprs[exprs..] {
            e.span = none;
        }
        for p in &mut self.pools.params.items[params..] {
            p.span = none;
        }
        for p in &mut self.pools.generic_params.items[generic_params..] {
            p.span = none;
        }
        for b in &mut self.pools.bounds.items[bounds..] {
            b.span = none;
        }
    }

    /// The standard library's `Measure` trait (`spec/types.md` §6), built as if parsed from
    ///
    /// ```noev
    /// pub trait Measure {
    ///     type Result: Copy
    ///     fn measure(mv self) -> Self::Result
    /// }
    /// ```
    ///
    /// Its parts have no source text, so their spans are empty.
    fn measure_trait(&mut self) -> ItemId {
        let at = Span::default();
        let symbol = |ast: &mut Ast, text: &str| ast.symbols.intern(text);
        let (measure_trait, result, measure, self_name, copy) = (
            symbol(self, "Measure"),
            symbol(self, "Result"),
            symbol(self, "measure"),
            symbol(self, "Self"),
            symbol(self, "Copy"),
        );
        let mark = self.mark::<Symbol>();
        self.push_to(copy);
        let copy_path = self.finish(mark);
        let mark = self.mark::<Bound>();
        self.push_to(Bound {
            path: copy_path,
            args: List::EMPTY,
            span: at,
        });
        let bounds = self.finish(mark);
        let mark = self.mark::<AssocType>();
        self.push_to(AssocType {
            name: result,
            bounds,
        });
        let types = self.finish(mark);
        let mark = self.mark::<Symbol>();
        self.push_to(self_name);
        self.push_to(result);
        let ret_path = self.finish(mark);
        let ret = self.push_type(TypeExpr {
            kind: TypeKind::Path(ret_path),
            span: at,
        });
        let f = self.push_fn(FnDecl {
            name: measure,
            name_span: at,
            generics: Generics::default(),
            vis: Vis::Pub,
            is_unsafe: false,
            is_rev: false,
            is_circuit: false,
            test: TestKind::None,
            extern_kind: ExternKind::None,
            receiver: Some(Receiver {
                kind: OwnKind::Mv,
                span: at,
            }),
            params: List::EMPTY,
            ret: Some(ret),
            adj_fn: None,
            ctrl_fn: None,
            body: None,
            span: at,
        });
        let mark = self.mark::<FnId>();
        self.push_to(f);
        let fns = self.finish(mark);
        self.push_item(Item {
            kind: ItemKind::Trait {
                name: measure_trait,
                name_span: at,
                generics: Generics::default(),
                fns,
                types,
            },
            vis: Vis::Pub,
            span: at,
        })
    }

    pub(crate) fn set_items(&mut self, module: ModuleId, items: List<ItemId>) {
        self.modules[module.index()].items = items;
    }
}

/// An expression and where it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Expr {
    /// What kind of expression.
    pub kind: ExprKind,
    /// Where it is.
    pub span: Span,
}

/// The kinds of expression.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ExprKind {
    /// Something that could not be parsed. Already reported.
    Error,
    /// An integer literal.
    Int(u64),
    /// An integer literal too large for a `u64`; its value is the text of the span.
    BigInt,
    /// A float literal.
    Float(f64),
    /// An imaginary literal, `2.0i`: its imaginary part.
    Imag(f64),
    /// `true` or `false`.
    Bool(bool),
    /// A ket literal such as `|+0>`; the state is the text of the span.
    Ket {
        /// How many fixed labels it has: one qubit each.
        qubits: u32,
        /// Whether every label is `0` (`|0>`, `|00>`, …), with no computed labels.
        zero: bool,
        /// Its labels in order, when some are computed (`|0{b}>`); empty when all are fixed.
        parts: List<KetPart>,
    },
    /// A string literal, as text and interpolated values in order.
    Str(List<StrPart>),
    /// A single name: a variable, function, type, `self` or `Self`.
    Name(Symbol),
    /// A path with `::`, such as `Experiment::new`.
    Path(List<Symbol>),
    /// `()`.
    Unit,
    /// `(a, b)`.
    Tuple(List<ExprId>),
    /// `[a, b]`.
    Array(List<ExprId>),
    /// `[value; count]`.
    ArrayRepeat {
        /// The repeated value.
        value: ExprId,
        /// How many times.
        count: ExprId,
    },
    /// `Name { field: value, … }`.
    StructLit {
        /// The struct's name or path.
        path: ExprId,
        /// The fields, in source order.
        fields: List<FieldInit>,
    },
    /// `base.name`.
    Field {
        /// The value whose field is read.
        base: ExprId,
        /// The field.
        name: Symbol,
    },
    /// `base.0`.
    TupleIndex {
        /// The tuple.
        base: ExprId,
        /// The element.
        index: u32,
    },
    /// `base[index]`.
    Index {
        /// The array.
        base: ExprId,
        /// The index.
        index: ExprId,
    },
    /// `callee(args)`.
    Call {
        /// The function, usually a name or path.
        callee: ExprId,
        /// The arguments.
        args: List<ExprId>,
    },
    /// `receiver.method(args)`.
    MethodCall {
        /// The value the method is called on.
        receiver: ExprId,
        /// The method.
        method: Symbol,
        /// The arguments after the receiver.
        args: List<ExprId>,
    },
    /// `-x`, `~x`, `not x`.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// The operand.
        operand: ExprId,
    },
    /// `lhs op rhs`.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// The left operand.
        lhs: ExprId,
        /// The right operand.
        rhs: ExprId,
    },
    /// `mv place`, `ref place`, `mut place`.
    Own {
        /// Which ownership word.
        kind: OwnKind,
        /// The place it applies to.
        place: ExprId,
    },
    /// `adj call` or `adj { … }`.
    Adj(ExprId),
    /// `expr?`: unwrap `Option<T>` / `Result<T, E>` or return early with `None` / `Err(e)`.
    Try(ExprId),
    /// `<s| operand`: a measurement test.
    BraTest {
        /// The bra literal, including `<` and `|`.
        state: Span,
        /// How many fixed labels it has: one qubit each.
        qubits: u32,
        /// Its labels in order, when some are computed; empty when all are fixed.
        parts: List<KetPart>,
        /// The value measured.
        operand: ExprId,
    },
    /// `<ψ| x`: a measurement test against the state a preparation makes, by undoing it on
    /// `x` and testing for all zeros (`spec/ownership.md` §12).
    PrepTest {
        /// The preparation: a call.
        prep: ExprId,
        /// The value measured.
        operand: ExprId,
    },
    /// `<φ|ψ>` (no observable), an amplitude, or `<φ| H |ψ>` with different preparations, a
    /// transition value: a `Complex` (`spec/types.md` §3).
    Overlap {
        /// The bra's preparation: a ket expression or a call.
        bra: ExprId,
        /// The ket's preparation.
        ket: ExprId,
        /// The observable, for a transition value.
        observable: Option<ExprId>,
        /// The standard error wanted of each part when estimated (`within`).
        precision: Option<ExprId>,
    },
    /// `<ψ| observable |ψ>`: an expectation value. Both sides were checked to be the same
    /// preparation, so only one is kept.
    Expectation {
        /// The preparation: a call or a ket.
        prep: ExprId,
        /// The observable.
        observable: ExprId,
        /// `within ε`: the standard error wanted when it is estimated.
        precision: Option<ExprId>,
    },
    /// `{ … }`.
    Block(BlockId),
    /// `if cond { … } else …`.
    If {
        /// The condition.
        cond: ExprId,
        /// The `then` block.
        then: BlockId,
        /// The `else` block or `else if`, if any.
        otherwise: Option<ExprId>,
    },
    /// `while cond { … }`.
    While {
        /// The condition.
        cond: ExprId,
        /// The body.
        body: BlockId,
    },
    /// `loop { … }`.
    Loop(BlockId),
    /// `sample shots { … }`: the distribution of the block's results over `shots` separate
    /// runs of it.
    Sample {
        /// How many runs.
        shots: ExprId,
        /// The run.
        body: BlockId,
    },
    /// `match scrutinee { pattern => body, … }`.
    Match {
        /// The value matched.
        scrutinee: ExprId,
        /// The arms, in order.
        arms: List<Arm>,
    },
    /// `for var in start..end { … }` or `for var in start..=end { … }`.
    For {
        /// The loop variable.
        var: Symbol,
        /// The first value.
        start: ExprId,
        /// The end value (exclusive unless `inclusive` is `true`).
        end: ExprId,
        /// `true` for `..=`, `false` for `..`.
        inclusive: bool,
        /// The body.
        body: BlockId,
    },
    /// `for var in iter { … }`: iteration over an array, `Vec`, or `std::iter::Iterator`.
    ForEach {
        /// The loop variable.
        var: Symbol,
        /// The iterable expression.
        iter: ExprId,
        /// The body.
        body: BlockId,
    },
    /// `ctrl a, !b { … }`.
    Ctrl {
        /// The control places, each positive (`a`) or negated (`!a`).
        controls: List<CtrlControl>,
        /// The controlled body.
        body: BlockId,
    },
    /// `with { … } do { … }`.
    With {
        /// The block that is undone afterwards.
        with: BlockId,
        /// The block run in between.
        body: BlockId,
    },
    /// `unsafe { … }`.
    Unsafe(BlockId),
    /// `[mv] |params| [-> ret] body` or `[mv] || [-> ret] body`: a closure (`spec/types.md` §6).
    Closure {
        /// Whether prefixed with `mv` to move captured outer variables into the closure.
        is_move: bool,
        /// The closure's parameters.
        params: List<ClosureParam>,
        /// Optional explicit return type.
        ret: Option<TypeId>,
        /// The closure's body expression.
        body: ExprId,
    },
}

/// One parameter of a closure: `x` or `x: Type`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClosureParam {
    /// Parameter name.
    pub name: Symbol,
    /// Span of the name.
    pub name_span: Span,
    /// Optional explicit type annotation.
    pub ty: Option<TypeId>,
    /// Full parameter span.
    pub span: Span,
}

/// One control place in a `ctrl` block: `a` (control on \|1⟩) or `!a` (control on \|0⟩).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CtrlControl {
    /// The control place expression.
    pub expr: ExprId,
    /// `true` for a negative control (`!a`, controlling on \|0⟩).
    pub negated: bool,
}

/// Unary operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    /// `-`
    Neg,
    /// `~`
    BitNot,
    /// `not`
    Not,
}

/// Binary operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(missing_docs)] // Each variant is named for its operator.
pub enum BinaryOp {
    Or,
    And,
    Eq,
    NotEq,
    Lt,
    Le,
    Gt,
    Ge,
    BitOr,
    BitXor,
    BitAnd,
    Shl,
    Shr,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

impl BinaryOp {
    /// How the operator is written.
    pub fn as_str(self) -> &'static str {
        use BinaryOp::*;
        match self {
            Or => "or",
            And => "and",
            Eq => "==",
            NotEq => "!=",
            Lt => "<",
            Le => "<=",
            Gt => ">",
            Ge => ">=",
            BitOr => "|",
            BitXor => "^",
            BitAnd => "&",
            Shl => "<<",
            Shr => ">>",
            Add => "+",
            Sub => "-",
            Mul => "*",
            Div => "/",
            Rem => "%",
        }
    }
}

/// Assignment operators: `=` and the compound forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignOp {
    /// `=`
    Assign,
    /// `op=`, such as `+=`.
    Compound(BinaryOp),
}

/// The three ownership words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnKind {
    /// `mv`: give the value away.
    Mv,
    /// `ref`: lend it to be read.
    Ref,
    /// `mut`: lend it to be changed.
    Mut,
}

impl OwnKind {
    /// How the word is written.
    pub fn as_str(self) -> &'static str {
        match self {
            OwnKind::Mv => "mv",
            OwnKind::Ref => "ref",
            OwnKind::Mut => "mut",
        }
    }
}

/// A piece of a ket or bra with computed labels (`spec/types.md` §3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum KetPart {
    /// A fixed label, such as `0` or `(+i)`.
    Label(crate::state::Label),
    /// `{expr}`: a `Bit`, `[Bit; N]`, `State` or `[State; N]`.
    Value(ExprId),
}

/// A piece of a string literal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StrPart {
    /// Literal text, with escapes already decoded.
    Text(Symbol),
    /// `{expr}` or `{expr:spec}`.
    Value {
        /// The interpolated expression.
        expr: ExprId,
        /// How to format it.
        spec: Option<FormatSpec>,
    },
}

/// A format spec: `{x:>8.3}` and the like (`spec/types.md` §7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatSpec {
    /// The padding character; a space unless given.
    pub fill: char,
    /// Alignment within `width`; the type's default when absent.
    pub align: Option<Align>,
    /// `+`: always show the sign.
    pub plus: bool,
    /// `0`: pad numbers with zeros after the sign.
    pub zero: bool,
    /// The minimum width.
    pub width: Option<u32>,
    /// Digits after the decimal point.
    pub precision: Option<u32>,
    /// Another representation: binary, octal, hexadecimal or exponent.
    pub kind: Option<FormatKind>,
    /// Where the spec is written.
    pub span: Span,
}

/// Alignment in a format spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    /// `<`
    Left,
    /// `>`
    Right,
    /// `^`
    Center,
}

/// A format spec's representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatKind {
    /// `b`
    Binary,
    /// `o`
    Octal,
    /// `x`
    Hex,
    /// `X`
    HexUpper,
    /// `e`
    Exponent,
}

/// `name: value` in a struct literal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FieldInit {
    /// The field.
    pub name: Symbol,
    /// The value, or `None` for the shorthand `name`, meaning `name: name`.
    pub value: Option<ExprId>,
    /// Where the field initialiser is.
    pub span: Span,
}

/// A block of statements.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Block {
    /// The statements, in order.
    pub stmts: List<StmtId>,
    /// From `{` to `}`.
    pub span: Span,
}

/// A statement and where it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stmt {
    /// What kind of statement.
    pub kind: StmtKind,
    /// Where it is.
    pub span: Span,
}

/// The kinds of statement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StmtKind {
    /// `let [mut] pat [: ty] = init`.
    Let {
        /// Whether it is `let mut`.
        mutable: bool,
        /// What is bound.
        pat: PatId,
        /// The annotated type, if any.
        ty: Option<TypeId>,
        /// The value.
        init: ExprId,
    },
    /// `place op value`.
    Assign {
        /// `=` or a compound operator.
        op: AssignOp,
        /// What is assigned to.
        place: ExprId,
        /// The new value.
        value: ExprId,
    },
    /// `return [value]`.
    Return(Option<ExprId>),
    /// `break` or `break expr`.
    Break(Option<ExprId>),
    /// `continue`.
    Continue,
    /// `assert cond [, msg]`.
    Assert {
        /// The condition, which must be `Bool`.
        cond: ExprId,
        /// Optional failure message, which must be `String`.
        msg: Option<ExprId>,
    },
    /// An expression used as a statement.
    Expr {
        /// The expression.
        expr: ExprId,
        /// Whether a `;` follows it. A block's value is its last statement if that is an
        /// expression without one.
        semi: bool,
    },
}

/// A pattern and where it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pat {
    /// What kind of pattern.
    pub kind: PatKind,
    /// Where it is.
    pub span: Span,
}

/// The kinds of pattern.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PatKind {
    /// A variable.
    Name(Symbol),
    /// `_`.
    Wildcard,
    /// `(a, b)`.
    Tuple(List<PatId>),
    /// `[a, b]`: one pattern per element of an array.
    Array(List<PatId>),
    /// An enum variant: `Basis::X`, `Some(q)`, `Outcome::Retry { attempts }`.
    Variant {
        /// The variant's path: `[Basis, X]`, or one name for `Some`, `None`, `Ok`, `Err`.
        path: List<Symbol>,
        /// The variant's data, if the pattern takes it apart.
        data: PatData,
    },
    /// `A | B`: matches if any alternative fits.
    Or(List<PatId>),
    /// A literal the value must equal: `0`, `-1`, `true`, `"yes"`.
    Literal(PatLiteral),
}

/// The data part of a variant pattern.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PatData {
    /// No data: `Basis::X`.
    None,
    /// Values: `Some(q)`.
    Tuple(List<PatId>),
    /// Named fields: `Outcome::Retry { attempts }`, with `..` for the rest.
    Fields {
        /// The fields named; a field alone binds a variable of its name.
        fields: List<FieldPat>,
        /// Whether `..` ends the list.
        rest: bool,
    },
}

/// `field: pattern`, or `field` alone, in a variant pattern.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FieldPat {
    /// The field.
    pub name: Symbol,
    /// Its pattern. The parser makes `field` alone into `field: field`, so it is always
    /// there.
    pub pat: Option<PatId>,
    /// Where it is.
    pub span: Span,
}

/// A literal in a pattern.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PatLiteral {
    /// An integer (also a `Bit` where one is expected).
    Int(i64),
    /// `true` or `false`.
    Bool(bool),
    /// A string, interned.
    Str(Symbol),
}

/// One arm of a `match`: `pattern => body`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Arm {
    /// What the value must fit.
    pub pat: PatId,
    /// Optional `if cond` guard checked after `pat` matches.
    pub guard: Option<ExprId>,
    /// The arm's value.
    pub body: ExprId,
    /// The whole arm.
    pub span: Span,
}

/// An enum variant declaration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VariantDecl {
    /// The variant's name.
    pub name: Symbol,
    /// Its data.
    pub data: VariantData,
    /// Where it is.
    pub span: Span,
}

/// What an enum variant holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VariantData {
    /// Nothing.
    Unit,
    /// Values, by position: `Success(Bit)`.
    Tuple(List<TypeId>),
    /// Named fields: `Retry { attempts: Int }`.
    Fields(List<FieldDecl>),
}

/// A type annotation and where it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TypeExpr {
    /// What kind of type.
    pub kind: TypeKind,
    /// Where it is.
    pub span: Span,
}

/// A place named in a type's borrow annotation: `a`, `self`, or `self.state`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BorrowPlace {
    /// The starting parameter name, or `self`.
    pub root: Symbol,
    /// Any field names after it, in order (`state` in `self.state`).
    pub fields: List<Symbol>,
    /// Where it is.
    pub span: Span,
}

/// The kinds of type annotation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TypeKind {
    /// Something that could not be parsed. Already reported.
    Error,
    /// A named type, such as `Int` or `Experiment`, or a path.
    Path(List<Symbol>),
    /// A named type with type arguments, such as `Distribution<(Bit, Bit)>`.
    Generic {
        /// The type's name or path.
        path: List<Symbol>,
        /// The type arguments.
        args: List<TypeId>,
    },
    /// A named or generic type with a borrow annotation, such as `Window[r]`.
    Borrowed {
        /// The underlying type.
        inner: TypeId,
        /// The places it may borrow from.
        borrows: List<BorrowPlace>,
    },
    /// `ref T`, `mut T`, `ref[a, b] T` or `mut[self.state] T`.
    Ref {
        /// Whether it is `mut T`.
        mutable: bool,
        /// Any places named in `[…]`; empty when elided or inferred.
        borrows: List<BorrowPlace>,
        /// The referenced type.
        inner: TypeId,
    },
    /// `()`.
    Unit,
    /// `(A, B)`.
    Tuple(List<TypeId>),
    /// `[T; N]`.
    Array {
        /// The element type.
        elem: TypeId,
        /// The length.
        len: Len,
    },
    /// A size given as a type argument, as in `Register<8>`.
    Size(u64),
    /// A size computed from size parameters, as a type argument: `Register<{N + 1}>`.
    SizeExpr(ExprId),
    /// `extern "C" fn(A, B) -> R`: a C function pointer type (`spec/interop.md` §3).
    ExternCFn {
        /// The parameter types, in order.
        params: List<TypeId>,
        /// The return type, if not `()`.
        ret: Option<TypeId>,
    },
    /// `impl Bound + …`: anonymous bounded generic type parameter (`spec/types.md` §6).
    ImplTrait(List<Bound>),
}

/// An array's length: a number, a size parameter, or a sum of them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Len {
    /// A fixed length.
    Int(u64),
    /// A size parameter: `N` in `[Qubit; N]`.
    Param(Symbol),
    /// A size computed from size parameters: `N + 1` in `[Qubit; N + 1]`.
    Expr(ExprId),
}

/// A top-level item and where it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Item {
    /// What kind of item.
    pub kind: ItemKind,
    /// Where it can be used from.
    pub vis: Vis,
    /// Where it is.
    pub span: Span,
}

/// Where an item, field or method can be used from (`spec/modules.md` §4).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Vis {
    /// No marker, or `pub(self)`: its own module and the modules inside it.
    #[default]
    Private,
    /// `pub(super)`: its parent module and the modules inside it.
    Super,
    /// `pub(in path)`: the named module, which contains this one, and the modules inside it.
    In {
        /// The module's path.
        path: List<Symbol>,
        /// Where the path is.
        span: Span,
    },
    /// `pub(pkg)`: the whole package.
    Pkg,
    /// `pub`: everywhere.
    Pub,
}

/// One name a `use` declaration imports, with its braces flattened: `use a::{b, c as d}` is
/// two imports, `a::b` and `a::c as d`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Import {
    /// The item's path, ending with its name. For `self` in braces, the module's path; for a
    /// glob import, the module whose items it imports.
    pub path: List<Symbol>,
    /// The name it is imported as, from `as`: `_` imports a trait's methods without its name.
    /// Without `as`, the path's last name.
    pub alias: Option<Symbol>,
    /// Whether it is a glob import, `use m::*`.
    pub glob: bool,
    /// Where it is.
    pub span: Span,
}

/// The kinds of top-level item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ItemKind {
    /// Something that could not be parsed, or is not supported yet. Already reported.
    Error,
    /// A function.
    Fn(FnId),
    /// `extern "C" { fn … }`: imported C functions (`spec/interop.md` §3).
    ExternBlock(List<FnId>),
    /// `use …`: the names it imports.
    Use(List<Import>),
    /// A struct with its fields and methods.
    Struct {
        /// The struct's name.
        name: Symbol,
        /// Where the name is.
        name_span: Span,
        /// Its generic parameters.
        generics: Generics,
        /// The fields, in declaration order.
        fields: List<FieldDecl>,
        /// Methods and associated functions.
        methods: List<FnId>,
        /// Whether declared `extern "C" struct` with C layout (`spec/interop.md` §3).
        is_extern_c: bool,
    },
    /// An enum with its variants and methods.
    Enum {
        /// The enum's name.
        name: Symbol,
        /// Where the name is.
        name_span: Span,
        /// Its generic parameters.
        generics: Generics,
        /// The variants, in declaration order.
        variants: List<VariantDecl>,
        /// Methods and associated functions.
        methods: List<FnId>,
    },
    /// `type Name = Type`: another name for a type.
    Type {
        /// The alias.
        name: Symbol,
        /// Where the name is.
        name_span: Span,
        /// The type it names.
        ty: TypeId,
    },
    /// `const NAME: Type = expr`: a module-level classical constant.
    Const {
        /// The constant's name.
        name: Symbol,
        /// Where the name is.
        name_span: Span,
        /// The declared type.
        ty: TypeId,
        /// The initialiser expression.
        value: ExprId,
    },
    /// `trait Name { … }`.
    Trait {
        /// The trait's name.
        name: Symbol,
        /// Where the name is.
        name_span: Span,
        /// Its generic parameters.
        generics: Generics,
        /// Required and provided functions.
        fns: List<FnId>,
        /// Associated types.
        types: List<AssocType>,
    },
    /// `impl Trait for Type { … }`.
    Impl {
        /// Its generic parameters: `impl<T: Measure> Measure for Pair<T, T>`.
        generics: Generics,
        /// The trait, with its arguments.
        bound: Bound,
        /// The type it is implemented for.
        ty: TypeId,
        /// The functions.
        fns: List<FnId>,
        /// Associated type definitions.
        types: List<TypeAlias>,
    },
}

/// Generic parameters and `where` bounds (`spec/types.md` §6).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Generics {
    /// The parameters, in order.
    pub params: List<GenericParam>,
    /// `where T: Bound, …`: more bounds on parameters, by name.
    pub wheres: List<WherePred>,
}

impl Generics {
    /// Whether there are no parameters.
    pub fn is_empty(&self) -> bool {
        self.params.is_empty()
    }
}

/// A generic parameter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GenericParam {
    /// Its name.
    pub name: Symbol,
    /// A type or a size.
    pub kind: GenericKind,
    /// Where it is.
    pub span: Span,
}

/// What a generic parameter stands for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GenericKind {
    /// A type, with the bounds written on it: `T: Measure`, or `Rhs = Self` on a trait.
    Type {
        /// Its bounds.
        bounds: List<Bound>,
        /// Its default type, if written (`= Self`), allowed on traits.
        default: Option<TypeId>,
    },
    /// A size: `const N: Int`, or `const N: Int = 1` on a trait.
    Size {
        /// Its type, `Int`.
        ty: TypeId,
        /// Its default size, if written (`= 1`), allowed on traits.
        default: Option<TypeId>,
    },
}

/// A bound: a trait, with its arguments, such as `Measure<Result = Bit>` or `Oracle<4>`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bound {
    /// The trait's path.
    pub path: List<Symbol>,
    /// Its arguments.
    pub args: List<BoundArg>,
    /// Where it is.
    pub span: Span,
}

/// An argument of a bound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BoundArg {
    /// A type or a size, by position.
    Type(TypeId),
    /// `Name = Type`: an associated type, fixed.
    Assoc {
        /// The associated type's name.
        name: Symbol,
        /// The type it must be.
        ty: TypeId,
    },
}

/// The constraint in a [`WherePred`]: either trait bounds (`T: Bound`) or an equality
/// constraint (`T == Qubit`, `R == C`, `R == 2`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WherePredKind {
    /// `T: Bound + …`
    Bounds(List<Bound>),
    /// `T == Type` or `R == Size`
    Eq(TypeId),
}

/// `T: Bound + …` or `R == C` in a `where` clause or `where` block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WherePred {
    /// The parameter.
    pub name: Symbol,
    /// Its bounds or equality target.
    pub kind: WherePredKind,
    /// Where it is.
    pub span: Span,
}

/// `type Name: Bound` in a trait.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AssocType {
    /// Its name.
    pub name: Symbol,
    /// What every `impl`'s type must satisfy.
    pub bounds: List<Bound>,
}

/// What kind of `extern` declaration a function is (`spec/interop.md` §2–3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExternKind {
    /// An ordinary Noev function.
    #[default]
    None,
    /// `extern fn name(…) -> R`: a host function provided by an embedding host.
    Host,
    /// `extern "C" { fn name(…) -> R }`: an imported C function (unsafe to call).
    CImport,
    /// `extern "C" fn name(…) -> R { … }`: a Noev function callable from C.
    CExport,
}

/// Whether a function is a test (`spec/testing.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TestKind {
    /// An ordinary function.
    #[default]
    None,
    /// `test fn name()`: must succeed without runtime error.
    Pass,
    /// `test(fail)` or `test(fail = "substring")`: must fail with a runtime error (matching the
    /// optional substring).
    Fail(Option<Symbol>),
}

/// A function or method declaration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FnDecl {
    /// The function's name.
    pub name: Symbol,
    /// Where the name is.
    pub name_span: Span,
    /// Its generic parameters and `where` bounds.
    pub generics: Generics,
    /// Where it can be used from. For a function item, the item's visibility.
    pub vis: Vis,
    /// Whether it is `unsafe fn`.
    pub is_unsafe: bool,
    /// Whether it is `rev fn`.
    pub is_rev: bool,
    /// Whether it is `circuit fn`.
    pub is_circuit: bool,
    /// Whether this is a `test fn` (`spec/testing.md`).
    pub test: TestKind,
    /// Whether this is a host `extern fn`, an `extern "C"` import, or an `extern "C" fn` export.
    pub extern_kind: ExternKind,
    /// `mv self`, `ref self` or `mut self`, for methods.
    pub receiver: Option<Receiver>,
    /// The other parameters.
    pub params: List<Param>,
    /// The return type, if not `()`.
    pub ret: Option<TypeId>,
    /// Optional custom adjoint function (`adj = inv_fn`) on `unsafe rev fn` (`spec/ownership.md` §11).
    pub adj_fn: Option<(Symbol, Span)>,
    /// Optional custom controlled function (`ctrl = ctrl_fn`) on `unsafe rev fn` (`spec/ownership.md` §11).
    pub ctrl_fn: Option<(Symbol, Span)>,
    /// The body. Only trait, host `extern fn`, and `extern "C"` import declarations may omit it.
    pub body: Option<BlockId>,
    /// The whole declaration.
    pub span: Span,
}

impl FnDecl {
    /// Whether this function is declared without a Noev body (`extern fn` or `extern "C"` import).
    pub fn is_foreign_import(self) -> bool {
        matches!(self.extern_kind, ExternKind::Host | ExternKind::CImport)
    }
}

/// A method's receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receiver {
    /// How the method takes `self`.
    pub kind: OwnKind,
    /// Where it is.
    pub span: Span,
}

/// A function parameter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Param {
    /// The parameter's name.
    pub name: Symbol,
    /// Its type.
    pub ty: TypeId,
    /// Where it is.
    pub span: Span,
}

/// A struct field declaration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FieldDecl {
    /// The field's name.
    pub name: Symbol,
    /// Where it can be used from. Fields of enum variants are as visible as their enum.
    pub vis: Vis,
    /// Its type.
    pub ty: TypeId,
    /// Where it is.
    pub span: Span,
}

/// `type Name = Type` in an `impl` block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TypeAlias {
    /// The associated type's name.
    pub name: Symbol,
    /// What it is.
    pub ty: TypeId,
}

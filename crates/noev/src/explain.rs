//! Concise built-in reference (`noev guide`) and error/topic explanations (`noev explain`).

/// The canonical concise syntax & quick-reference document (`spec/syntax.md`).
pub const GUIDE_MD: &str = include_str!("../../../spec/syntax.md");

/// Returns an explanation for an error code (`N001`–`N024`) or topic name, or `None` if unknown.
pub fn explain(query: &str) -> Option<String> {
    let raw = query.trim();
    let upper = raw.to_ascii_uppercase();
    // Accept `N001`, `n001`, or bare `1`/`001`.
    let code = if upper.starts_with('N') && upper.len() == 4 && upper[1..].bytes().all(|b| b.is_ascii_digit()) {
        upper.clone()
    } else if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = raw.parse::<u32>() {
            format!("N{n:03}")
        } else {
            upper.clone()
        }
    } else {
        upper.clone()
    };

    if let Some(body) = explain_code(&code) {
        return Some(body.to_string());
    }
    match raw.to_ascii_lowercase().as_str() {
        "list" | "all" | "index" => Some(code_index()),
        "ownership" | "mv" | "move" => Some(TOPIC_OWNERSHIP.to_string()),
        "borrow" | "borrowing" | "ref" | "mut" | "lifetimes" => Some(TOPIC_BORROWING.to_string()),
        "rev" | "adj" | "ctrl" | "reversibility" | "with" => Some(TOPIC_REVERSIBILITY.to_string()),
        "circuit" | "circuits" | "sample" | "execution" => Some(TOPIC_CIRCUITS.to_string()),
        "ket" | "kets" | "bra" | "bras" | "expectation" => Some(TOPIC_KETS.to_string()),
        "test" | "testing" => Some(TOPIC_TESTING.to_string()),
        "where" | "generics" => Some(TOPIC_WHERE.to_string()),
        "rust" | "rust-diff" | "qiskit" => Some(TOPIC_RUST_DIFF.to_string()),
        _ => None,
    }
}

/// Lists all valid `noev explain` codes and topics.
pub fn code_index() -> String {
    let mut out = String::from("Error codes (run `noev explain <code>` for details):\n\n");
    for (code, title) in CODE_SUMMARIES {
        out.push_str(&format!("  {code}  {title}\n"));
    }
    out.push_str(
        "\nTopics:\n\
         \x20 ownership      Linearity, `mv`, and consumption rules\n\
         \x20 borrowing      `ref`, `mut`, implicit quantum lends, and place-based borrows\n\
         \x20 reversibility  `rev fn`, `ctrl`, `adj`, and `with`/`do` uncomputation\n\
         \x20 circuits       `sample`, `circuit fn`, and circuit vs shot-by-shot execution\n\
         \x20 kets           Ket literals, bra tests, expectation values, and amplitudes\n\
         \x20 testing        `test fn`, `--doc`, and `std::testing` assertions\n\
         \x20 where          Equality constraints (`R == C`, `T == Qubit`) and `where` blocks\n\
         \x20 rust-diff      Key syntax differences from Rust and Qiskit\n",
    );
    out
}

const CODE_SUMMARIES: &[(&str, &str)] = &[
    ("N001", "Move without `mv`"),
    ("N002", "Use after move"),
    ("N003", "Linear value not consumed"),
    ("N004", "`mv` where a reference is expected"),
    ("N005", "Conflicting lends (including `ctrl` controls)"),
    ("N006", "Move while lent"),
    ("N007", "Move out of a reference"),
    ("N008", "Reference outlives its value"),
    ("N009", "Moved in only some branches"),
    ("N010", "Moved inside a loop"),
    ("N011", "Partially moved value used as a whole"),
    ("N012", "Moving an array element with a non-constant index"),
    ("N013", "Irreversible operation in a reversible context"),
    ("N014", "`adj` on something that is not reversible"),
    ("N015", "Change without `let mut`"),
    ("N016", "Classical value lent for changing without `mut`"),
    ("N017", "Indices not proven different"),
    ("N018", "Qubit index not proven in range"),
    ("N019", "Unsafe operation outside `unsafe`"),
    ("N020", "A repeated run (`sample`) is not repeatable"),
    ("N021", "A `circuit fn` is not a circuit"),
    ("N022", "A repeated run (`sample`) prints"),
    ("N023", "A bra's preparation is not reversible"),
    ("N024", "A size that subtracts is not proven at least 0"),
];

fn explain_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "N001" => "\
N001: Move without `mv`

Non-copyable values (qubits, structs/arrays holding qubits, and affine types like `Vec<T>`)
never move implicitly. Every ownership transfer must be marked with `mv`.

Wrong:
    let q = |0>
    let b = q.measure()

Fixed:
    let q = |0>
    let b = mv q.measure()

Tip: `noev check --fix` can insert missing `mv` keywords automatically.
",
        "N002" => "\
N002: Use after move

A variable was moved with `mv` (for example by `measure`, `discard`, or passing by value)
and then accessed again.

Wrong:
    let q = |0>
    let b = mv q.measure()
    q.x()

Fixed:
    let q = |0>
    q.x()
    let b = mv q.measure()
",
        "N003" => "\
N003: Linear value not consumed

A `Qubit` (or any struct/enum/tuple/array containing one) reached the end of its scope
without being consumed or proven to be in |0>. Silently dropping a qubit would hide a
physical measurement if it is entangled.

Wrong:
    fn leak() {
        let q = |+>
    }

Fixed (pick the one matching your intent):
    mv q.measure()   // measure and consume
    mv q.discard()   // reset to |0> and release (irreversible)
    mv q             // return it to the caller
    with { let q = |0>; ... } do { ... }  // uncompute and auto-release
",
        "N004" => "\
N004: `mv` where a reference is expected

You wrote `mv x`, but the callee takes `ref T` or `mut T` (a lend, not ownership).

Wrong:
    let q = |0>
    h(mv q)

Fixed:
    let q = |0>
    h(q)       // or `h(mut q)` / `q.h()`

Tip: `noev check --fix` can remove redundant `mv` keywords automatically.
",
        "N005" => "\
N005: Conflicting lends (including `ctrl` controls)

A place is lent mutably while another lend (`ref` or `mut`, including a `ctrl` control)
of an overlapping place is still live. In quantum code this prevents physically impossible
self-controlled gates such as `ctrl a { a.x() }` or `swap(a, a)`.

Wrong:
    let a = |+>
    ctrl a { a.x() }

Fixed:
    let a = |+>
    let b = |0>
    ctrl a { b.x() }
",
        "N006" => "\
N006: Move while lent

A value cannot be moved (`mv`) while a reference (`ref`/`mut`) or `match` lend to it is
still live on a path that uses that reference again.

Wrong:
    let q = |0>
    let r = ref q
    let b = mv q.measure()
    ctrl r {}

Fixed:
    let q = |0>
    let r = ref q
    ctrl r {}
    let b = mv q.measure()
",
        "N007" => "\
N007: Move out of a reference

A function or method needs ownership (`mv`), but the value is behind a `ref` or `mut`
reference. This also happens when chaining a consuming method directly on a gate call,
since gates return `mut Qubit`.

Wrong:
    let q = |0>
    let b = q.h().measure()

Fixed:
    let q = |0>
    q.h()
    let b = mv q.measure()
",
        "N008" => "\
N008: Reference outlives its value

A reference (`ref`/`mut`) escapes the block or function that owns the referenced local.

Wrong:
    fn bad() -> mut Qubit {
        let q = |0>
        mut q
    }

Fixed:
    fn good() -> Qubit {
        let q = |0>
        mv q
    }
",
        "N009" => "\
N009: Moved in only some branches

A linear value declared before an `if`, `match`, or short-circuit `and`/`or` must be
consumed on either every branch or none.

Wrong:
    let q = |+>
    if flag {
        mv q.discard()
    }

Fixed:
    let q = |+>
    if flag {
        mv q.discard()
    } else {
        let _ = mv q.measure()
    }
",
        "N010" => "\
N010: Moved inside a loop

A linear or affine variable declared outside a `for`/`while`/`loop` cannot be moved inside
the loop body because the next iteration would use it after move.

Wrong:
    let q = |0>
    for i in 0..3 {
        mv q.discard()
    }

Fixed:
    for i in 0..3 {
        let q = |0>
        mv q.discard()
    }
",
        "N011" => "\
N011: Partially moved value used as a whole

One field of a struct/tuple was moved out, so the whole value can no longer be used as a
unit. Move or access the remaining fields individually.

Wrong:
    let b = mv pair.0.measure()
    consume(mv pair)

Fixed:
    let b0 = mv pair.0.measure()
    let b1 = mv pair.1.measure()
",
        "N012" => "\
N012: Moving an array element with a non-constant index

Moving `r[i]` for a runtime index `i` leaves an unknown hole in `r`. Move the whole array,
use `split::<K>(mv r)` with a compile-time constant, or operate on `r[i]` by lend.

Wrong:
    let r = |000>
    let b = mv r[i].measure()

Fixed:
    let r = |000>
    let bits = mv r.measure()
    let b = bits[i]
",
        "N013" => "\
N013: Irreversible operation in a reversible context

`rev fn`, `ctrl { ... }`, `adj`, and `with { ... }` require unitary/reversible operations.
Measurements (`measure`, `measure_reset`, `measure_in`), `reset`, `discard`, `sample`,
`amplitudes`, `print`/`eprint`, and OS I/O are irreversible.

Wrong:
    rev fn bad(q: mut Qubit) {
        q.reset()
    }

Fixed:
    // Use only unitary gates inside `rev` / `ctrl` / `adj` / `with`,
    // or remove `rev` if measurement/reset is intentional.
",
        "N014" => "\
N014: `adj` on something that is not reversible

`adj` can only invert a reversible gate, `rev fn`, or block containing only reversible ops.

Wrong:
    fn prep(q: mut Qubit) { q.reset(); q.h() }
    adj prep(q)

Fixed:
    rev fn prep(q: mut Qubit) { q.h() }
    adj prep(q)
",
        "N015" => "\
N015: Change without `let mut`

Mutating classical data (reassigning a variable, changing a classical field, or calling a
`mut self` method on a classical/hybrid struct) requires `let mut`. Pure qubits do not
need `let mut`.

Wrong:
    let count = 0
    count += 1

Fixed:
    let mut count = 0
    count += 1

Tip: `noev check --fix` can insert `mut` on simple `let` bindings automatically.
",
        "N016" => "\
N016: Classical value lent for changing without `mut`

Pure quantum arguments lend mutably implicitly (`h(q)`), but classical or hybrid arguments
must be explicitly marked `mut` at the call site so mutations remain visible.

Wrong:
    let mut n = 0
    bump(n)

Fixed:
    let mut n = 0
    bump(mut n)

Tip: `noev check --fix` can insert missing `mut` keywords automatically.
",
        "N017" => "\
N017: Indices not proven different

When two elements of the same qubit array are used together (e.g. `swap(r[i], r[j])` or
`ctrl r[i] { r[j].x() }`), the compiler must prove `i != j` to prevent aliasing.

Wrong:
    swap(r[i], r[j])

Fixed:
    assert i != j
    swap(r[i], r[j])
    // Or loop bounds that prove distinctness, e.g. `for j in i + 1..N`.
",
        "N018" => "\
N018: Qubit index not proven in range

Indexing a qubit array `r[i]` requires proving `0 <= i < N` at compile time.

Wrong:
    r[i].h()

Fixed:
    assert i >= 0 and i < N
    r[i].h()
    // Or `for i in 0..N { r[i].h() }`.
",
        "N019" => "\
N019: Unsafe operation outside `unsafe`

`release`, `extern \"C\"` calls, and inline `qasm(...)` require an `unsafe { ... }` block.

Wrong:
    mv q.release()

Fixed:
    unsafe { mv q.release() }
",
        "N020" => "\
N020: A repeated run (`sample`) is not repeatable

A `sample n { ... }` block runs `n` independent shots, so it cannot capture outer qubits,
references, or mutate outer variables.

Wrong:
    let q = |+>
    let d = sample 100 { q.h(); 0 }

Fixed:
    let d = sample 100 {
        let q = |+>
        mv q.measure()
    }
",
        "N021" => "\
N021: A `circuit fn` is not a circuit

A function marked `circuit fn` must compile to a single quantum circuit without classical
feedback that cannot be represented in the circuit (e.g. computing a gate angle from a
mid-circuit measurement or reading `amplitudes`).

Tip: run `noev build --emit=plan --message-format=json <file>` to inspect why a function
or `sample` fell back to shot-by-shot execution.
",
        "N022" => "\
N022: A repeated run (`sample`) prints

`print` and `eprint` are forbidden inside `sample n { ... }` blocks because `sample` may
compile to a single circuit job. Return the data from `sample` and print afterwards.

Wrong:
    let d = sample 100 { let b = mv (|+>).measure(); print(b); b }

Fixed:
    let d = sample 100 { mv (|+>).measure() }
    print(d)
",
        "N023" => "\
N023: A bra's preparation is not reversible

Measurement test bras `<prep()| mv q` uncompute `prep` before measuring in the Z basis,
so `prep` must be reversible (only unitary gates, no measurements/resets).

Wrong:
    fn bad() -> Qubit { let q = |0>; q.reset(); mv q }
    let ok = <bad()| mv target

Fixed:
    fn good() -> Qubit { let q = |0>; q.h(); mv q }
    let ok = <good()| mv target
",
        "N024" => "\
N024: A size that subtracts is not proven at least 0

Const array size arithmetic like `[Qubit; N - K]` must be proven non-negative at every
call site. Check that your const arguments satisfy `N >= K`.
",
        _ => return None,
    })
}

const TOPIC_OWNERSHIP: &str = "\
Ownership in Noev (`spec/ownership.md`)

1. Linear types: `Qubit` and any struct/enum/tuple/array containing a `Qubit` cannot be
   copied and cannot be silently dropped (`N003`). Consume them via `mv q.measure()`,
   `mv q.discard()`, returning `mv q`, or uncomputing in `with`/`do`.
2. Explicit moves: every ownership transfer is written `mv` (`N001`). A variable only
   becomes unusable at a visible `mv`.
3. Affine types: `mut T`, `Vec<T>`, `Map<K, V>`, `Set<T>`, and OS handles cannot be
   copied (`mv` required to move), but may be dropped freely.
4. Copyable types: numbers, `Bool`, `Bit`, `String`, `()`, `ref T` copy implicitly.
";

const TOPIC_BORROWING: &str = "\
Borrowing & Lifetimes in Noev (`spec/ownership.md` §4–§5)

- Shared reference: `ref T`, created with `ref x` (or omitted implicitly).
- Exclusive reference: `mut T`, created with `mut x` (omitted implicitly for pure quantum
  values like `h(q)`, required for classical/hybrid values like `bump(mut n)` — `N016`).
- No `*` dereference operator: reference variables stand directly for their referent.
- Non-lexical, path-sensitive lifetimes: borrows end after their last use on each path.
- Place-based borrow annotations (no `'a` lifetimes): write `ref[a, b] T` or `Window[r]`
  when returning a reference or struct containing references across a `pub` boundary.
";

const TOPIC_REVERSIBILITY: &str = "\
Reversibility & Uncomputation (`spec/ownership.md` §7–§9)

- `rev fn` promises a function is reversible (unitary); within a package, reversibility is
  also inferred automatically (inspect with `noev expand`).
- `ctrl a, !b { target.x() }` applies positive (`a`) and negative (`!b`) quantum controls.
- `adj q.s()`, `adj f(q)`, and `adj { ... }` invert any reversible call or block.
- `with { let a = |0>; ... } do { ... }` computes ancillas in `with`, uses them in `do`,
  and automatically runs `adj` of `with` and releases `a` in |0>.
- `unsafe rev fn f(...) adj = f_adj, ctrl = f_ctrl` supplies custom adjoint/controlled impls.
";

const TOPIC_CIRCUITS: &str = "\
Circuits & Execution (`spec/execution.md`)

- Every function call runs once; `sample n { ... } -> Distribution<T>` runs `n` shots.
- A `sample` block compiles to one circuit job when measurement outcomes are not used in
  classical control/arithmetic before the last quantum operation (simple `if bit` / `while`
  on classical bits also lowers to circuit-level classical control).
- Mark `circuit fn` to enforce circuit extraction at compile time (`N021`).
- Run `noev build --emit=plan --message-format=json <file>` to inspect circuit verdicts.
";

const TOPIC_KETS: &str = "\
Kets, Bras, Expectations, and Amplitudes (`spec/types.md`, `spec/core.md`)

- Kets allocate qubits: `|0>`, `|1>`, `|+>`, `|->`, `|(+i)>`, `|(-i)>`, `|01+>`, `|0{b}>`.
- Bras test against a basis or reversible preparation (consumes qubit via `mv`):
  `<1| mv q -> Bool`, `<+| mv q -> Bool`, `<bell()| mv pair -> Bool`.
- Expectation values: `<ansatz(t)| H |ansatz(t)> -> Float` (optional `within 0.001`).
- Overlaps / transitions: `<phi()|psi()> -> Complex`, `<phi()| H |psi()> -> Complex`.
- State inspection (simulator only): `use std::debug::amplitudes; amplitudes(r) -> [Complex; 2^N]`.
";

const TOPIC_TESTING: &str = "\
Testing in Noev (`spec/testing.md`)

- Write unit tests with `test fn name() { ... }` or expected failures with
  `test(fail) fn name()` / `test(fail = \"substring\") fn name()`.
- Run with `noev test [PATH] [FILTER] [--seed N] [--doc] [--message-format=json]`.
- Exact quantum assertions live in `std::testing`:
  `use std::testing::{assert_approx, assert_complex_approx, assert_state_close, assert_unitary_close}`
- Doc-tests (`noev test --doc <file-or-pkg>`):
  - Fenced ```noev blocks in `///` doc comments automatically see all non-test items
    defined in the same file, so you can call the documented function directly.
  - Bare statements are auto-wrapped in a `test fn` (helper `fn`/`struct` definitions are
    kept at top level). Tag blocks with `noev,compile_fail`, `noev,fail`, or `noev,ignore`.
";

const TOPIC_WHERE: &str = "\
Constrained Methods, Equality Constraints, and `where` Blocks (`spec/types.md` §6)

- `where` clauses accept both trait bounds (`T: Copy`) and equality constraints
  (`T == Qubit`, `R == C`, `R == 2`, `R == 2 * C`).
- Methods inside a generic `struct` or `enum` can constrain enclosing type/size parameters
  individually or in a shared `where ... { fn ... }` grouping block:

    struct Matrix<const R: Int, const C: Int> {
        data: [[Int; C]; R]

        where R == C {
            pub fn trace(ref self) -> Int { ... }
        }

        pub fn det(ref self) -> Int where R == 2, C == 2 { ... }
    }

- Free functions using `where` must declare their generic parameters in `<...>`:
  `fn dot<const A: Int, const B: Int>(a: [Int; A], b: [Int; B]) -> Int where A == B { ... }`
";

const TOPIC_RUST_DIFF: &str = "\
Key Differences from Rust & Qiskit (`spec/syntax.md` §1)

- References: `ref x` / `mut x` / `ref T` / `mut T` (not `&x` / `&mut x`).
- Method receivers: bare `self` is invalid — always write `ref self`, `mut self`, or `mv self`.
- Moves: explicit `mv x` (no implicit move of linear/affine values).
- Logic: `and`, `or`, `not` (not `&&`, `||`, `!`).
- Casts: `Float(n)`, `Int(x)` (not `n as Float`).
- Methods: declared inside `struct Foo { fn ... }` (not `impl Foo { ... }`); use `where`
  blocks inside `struct`/`enum` for specialized methods.
- Lifetimes: place-based `ref[a] T` (no `'a` lifetime parameters).
- Module root: `pkg::...` (not `crate::...`).
- Controlled gates: `ctrl a { b.x() }`, `ctrl a, b { c.x() }` (not `cx`/`cnot`/`ccx`).
- Output: `print(\"x = {x}\")` (no `!` macros like `println!`).
";

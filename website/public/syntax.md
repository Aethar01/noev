# Noev Syntax & Reference

A concise, self-contained reference for writing and verifying Noev (0.6.1) programs.
Read this once instead of guessing from Rust, Python, or Qiskit.

## 1. Key Differences from Rust and Qiskit

| If you are used to… | Write in Noev | Notes |
| --- | --- | --- |
| `&x`, `&mut x`, `&T`, `&mut T` | `ref x`, `mut x`, `ref T`, `mut T` | References auto-deref; there is no `*` |
| `fn f(self)` / `fn f(&self)` | `fn f(mv self)` / `fn f(ref self)` / `fn f(mut self)` | Bare `self` is invalid; always specify `ref`, `mut`, or `mv` |
| Implicit move | `mv x` | Every ownership move is written `mv` (`N001`), including `mv self` method calls (`mv q.measure()`, `mv h.finish()`) |
| `&&`, `\|\|`, `!cond` | `and`, `or`, `not cond` | Bitwise ops are `&`, `\|`, `^`, `~`; `!` is only for `ctrl !a` |
| `x as Float` / `x as Int` | `Float(x)` / `Int(x)` | `Bit -> Int` is `Int(b)` (and `Float(Int(b))` for `Float`); lossy float->int conversions are `.round()`, `.floor()` |
| `impl S { fn f(&mut self) {} }` | Put methods inside `struct S { ... }` | `impl Trait for Type` is for traits only; use `where R == C { fn ... }` or `where T == Qubit` inside `struct`/`enum` for specialized methods |
| `fn f<'a>(x: &'a T) -> &'a T` | `fn f(x: ref T) -> ref[x] T` | Place-based borrows; no lifetime parameters or HRTB |
| `use crate::foo` | `use pkg::foo` | Package root is `pkg` (not `crate`) |
| `#[test] fn f()` / `@test fn f()` | `test fn f()` | Expected failure: `test(fail) fn f()` or `test(fail = "msg") fn f()` |
| `cx(a, b)`, `ccx(a, b, c)`, `cz(a, b)` | `ctrl a { b.x() }`, `ctrl a, b { c.x() }`, `ctrl a { b.z() }` | Negative control: `ctrl !a { b.x() }` |
| `println!("x = {}", x)` | `print("x = {x}")` | No `!` macros; `{expr:spec}` string interpolation |
| `;` at end of every line | Optional | Newlines terminate statements |

## 2. Types, Linearity, and Literals

| Kind | Types | Copy? | Silent drop? |
| --- | --- | --- | --- |
| Copyable | `Int`, `Float`/`f64`, `f32`, `i8`..`i64`, `u8`..`u64`, `Complex`/`c64`, `c32`, `Bool`, `Bit`, `String`, `()`, `ref T`, `[Copy; N]` | yes | yes |
| Affine | `mut T`, `Vec<T>`, `Map<K, V>`, `Set<T>`, `IoStream`, `Stdin`, `TcpStream`, `TcpListener` | no | yes |
| Linear | `Qubit`, and any struct/enum/tuple/array containing one | no | **no** (`N003`) |

- **Pure quantum** types contain qubits and no classical data (`Qubit`, `[Qubit; N]`, pure quantum structs/tuples).
- **`let` vs `let mut`**: controls *classical* mutability. Qubits can always be acted on by gates (`let q = |0>; q.h()`).
- **Implicit lending**: `ref` can always be omitted; `mut` can be omitted for pure quantum values (`h(q)` or `q.h()`), while classical mutations must write `mut` (`bump(mut n)`, `N016`). Both method (`q.h()`) and free-function (`h(q)` / `h(mut q)`) forms are valid.
- **Quantum literals & operations**:
  - Kets (allocate qubits): `|0>`, `|1>`, `|+>`, `|->`, `|(+i)>`, `|(-i)>`, multi-qubit `|01+>`, computed `|0{b}>`, arrays `[|0>; N]`
  - Bras (measurement test → `Bool`, consumes via `mv`): `<0| mv q`, `<1| mv q`, `<+| mv q`, `<-| mv q`, `<bell()| mv pair`
  - Expectations & amplitudes: `<prep()| obs |prep()> -> Float`, `<phi()|psi()> -> Complex`, `<phi()| obs |psi()> -> Complex` (optional `within eps`)
  - Complex values: `1.0 + 2.0i`, `Complex(re)`, `Complex::polar(r, theta)`; methods `.re()`, `.im()`, `.abs()`, `.arg()`, `.conj()`, `.exp()`, `.sqrt()` (methods, not fields)
  - Const-size array ops: `split::<K>(mv r) -> ([T; K], [T; N - K])`, `concat(mv a, mv b) -> [T; N + M]`

## 3. Core Intrinsics & Gates (In Prelude)

- **Single-qubit gates** (method `q.g()` returning `mut Qubit` for chaining, or free `g(q)`):
  `x`, `y`, `z`, `h`, `s`, `t`, `rx(theta)`, `ry(theta)`, `rz(theta)`, `p(theta)`
- **Two-qubit / matrix gates**: `swap(a, b)`, `q.unitary(m)` / `r.unitary(m)`
- **Measurement & lifetime**:
  - `mv q.measure() -> Bit` (or `[Qubit; N]` → `[Bit; N]`) — consumes in Z basis
  - `mv q.measure_in(Basis::X) -> Bit` (`Basis::{X, Y, Z}`) — consumes in Pauli basis
  - `q.measure_reset() -> Bit` — measures and resets to `|0>` without consuming
  - `q.reset()` — resets to `|0>` (irreversible)
  - `mv q.discard()` — resets and releases a single `Qubit` (safe, irreversible; for `[Qubit; N]`, use `let _ = mv r.measure()`)
  - `unsafe { mv q.release() }` — releases assuming `|0>` (checked on simulator)
- **Control & reversibility**:
  - `ctrl a, !b { target.x() }` — positive (`a`) and negative (`!b`) quantum controls
  - `rev fn f(...)` — promises reversibility (also inferred within a package)
  - `adj f(q)` / `adj q.s()` / `adj { ... }` — inverse (adjoint) of reversible operations
  - `with { let a = |0>; ... } do { ... }` — compute, use, and automatically uncompute + release `a`
- **Observables**: `I()`, `X(i)`, `Y(i)`, `Z(i)` combined with `+`, `-`, `*`, scalar `Float * obs`
- **Sampling**: `sample n { ... } -> Distribution<T>` (methods: `.shots()`, `.count(v)`, `.probability(v)`, `.most_likely()`, `.len()`, `.outcomes()`, `.combine(other)`)
- **Output & assertions**: `print(...)`, `eprint(...)`, `assert cond`, `assert cond, "msg {val}"`
- **Built-in enums & constants**: `Option<T>::{Some(T), None}`, `Result<T, E>::{Ok(T), Err(E)}`, `?` operator, `Float::{PI, TAU, E}`

## 4. Standard Library Modules (`use std::...`)

- `std::quantum`: `Oracle<N>`, `Ansatz<N, P>`, `Hamiltonian`, `prepare_ansatz`, `vqe_energy`, `uniform`, `qft`, `iqft`, `phase_oracle`, `grover_diffuse`, `grover_search`, `QInt<N>`
- `std::testing`: `assert_approx(a, b, eps)`, `assert_complex_approx(a, b, eps)`, `assert_state_close(actual, expected, eps)` (pair with `std::debug::amplitudes`), `assert_unitary_close(actual, expected, eps)`
- `std::debug`: `amplitudes(r) -> [Complex; 2^N]` (simulator-only statevector inspection)
- `std::observables`: `P(i, bit)`, `PX(i, bit)`
- `std::fourier`: `fft(x)`, `ifft(x)`
- `std::state`: `State::{Zero, One, Plus, Minus, PlusI, MinusI}`
- `std::collections`: `Map<K, V>`, `Set<T>` (`Vec<T>` is in prelude)
- `std::iter`: `Iterator`, `std::convert::From`, `std::ops::*`, `std::cmp::{Eq, Ord}`
- `std::io`, `std::env`, `std::fs`, `std::net`, `std::backend`

## 5. Ownership Error Quick-Fix Table (`N001`–`N024`)

Run `noev explain N001` for full details and examples on any code.

| Code | Cause | Typical Fix |
| --- | --- | --- |
| `N001` | Move without `mv` | Prefix with `mv`: `mv q.measure()`, `consume(mv q)` |
| `N002` | Use after move | Lend with `ref`/`mut` earlier, or move later |
| `N003` | Linear value not consumed | `mv q.measure()`, `mv q.discard()`, return `mv q`, or uncompute in `with`/`do` |
| `N004` | `mv` where reference expected | Remove `mv` |
| `N005` | Conflicting lends (incl. `ctrl` overlap) | Use distinct qubits/fields, or end the first lend before starting the next |
| `N006` | Move while lent | Stop using the reference before `mv` |
| `N007` | Move out of a reference | Take owned `T` instead of `ref`/`mut T`, or break a gate chain before `mv q.measure()` |
| `N008` | Reference outlives its value | Return owned value or narrow the reference's scope |
| `N009` | Moved in only some branches | Consume in every branch (or none) |
| `N010` | Moved inside a loop | Move outside the loop, or bind fresh qubits inside |
| `N011` | Partially moved value used as a whole | Move/use remaining fields individually |
| `N012` | Moving array element with dynamic index | Move the whole array or `split` with a const index |
| `N013` | Irreversible op in `rev`/`ctrl`/`adj`/`with` | Remove `measure`/`reset`/`discard`/`print`/`sample`/I/O from reversible code |
| `N014` | `adj` on non-reversible target | Make the callee reversible (`rev fn`) or remove irreversible ops |
| `N015` | Classical mutation without `let mut` | Declare the binding `let mut x = ...` |
| `N016` | Classical mutable lend without `mut` | Write `f(mut x)` at the call site |
| `N017` | Array indices not proven distinct | Add `assert i != j` or use loop bounds proving `i < j` |
| `N018` | Qubit index not proven in range | Add `assert i >= 0 and i < N` or loop `for i in 0..N` |
| `N019` | Unsafe op outside `unsafe` | Wrap `release`, `extern "C"`, or `qasm(...)` in `unsafe { ... }` |
| `N020` | `sample` captures outer qubits/mutables | Create qubits inside `sample` and capture only copyable values |
| `N021` | `circuit fn` uses classical feedback not representable as a circuit | Remove non-circuit control/inspection or drop `circuit` |
| `N022` | Repeated run (`sample`) calls `print`/`eprint` | Return values from `sample` and print outside |
| `N023` | Bra preparation is not reversible | Use a reversible preparation function |
| `N024` | Const size subtraction not proven `>= 0` | Constrain const size arguments so `N - K >= 0` |

## 6. Idiomatic Patterns

### Bell Pair & Sampling
```noev
fn bell_pair() -> (Bit, Bit) {
    let a = |+>
    let b = |0>
    ctrl a { b.x() }
    (mv a.measure(), mv b.measure())
}

fn main() {
    let dist = sample 1000 { bell_pair() }
    print("p(00) = {dist.probability((0, 0)):.3}, p(11) = {dist.probability((1, 1)):.3}")
}
```

### Hybrid Struct (Methods Inside `struct`)
```noev
struct AnsatzState {
    angle: Float
    q: Qubit

    fn step(mut self) -> mut Self {
        self.q.ry(self.angle)
        mut self
    }

    fn finish(mv self) -> Bit {
        mv self.q.measure()
    }
}
```

### Constrained Methods (`where` Blocks & Equality Clauses)
```noev
struct Matrix<const R: Int, const C: Int> {
    data: [[Float; C]; R]

    where R == C {
        pub fn trace(ref self) -> Float {
            let mut sum = 0.0
            for i in 0..R { sum += self.data[i][i] }
            sum
        }
    }

    pub fn det(ref self) -> Float where R == 2, C == 2 {
        self.data[0][0] * self.data[1][1] - self.data[0][1] * self.data[1][0]
    }
}

struct Holder<T> {
    value: T
    where T == Qubit {
        rev fn flip(mut self) { self.value.x() }
        fn measure_inner(mv self) -> Bit { mv self.value.measure() }
    }
    where T: Copy { fn get(ref self) -> T { self.value } }
}
// Calling a `mv self` method always requires `mv`, including inside `assert`:
//   let h = Holder { value: |1> }
//   assert mv h.measure_inner() == 1
```
Free functions with `where` must declare their generic parameters in `<...>`, e.g.
`fn dot<const A: Int, const B: Int>(a: [Float; A], b: [Float; B]) -> Float where A == B { ... }`.

### Compute / Use / Uncompute (`with` / `do`)
```noev
rev fn toffoli_phase(a: ref Qubit, b: ref Qubit, target: mut Qubit) {
    with {
        let scratch = |0>
        ctrl a, b { scratch.x() }
    } do {
        ctrl scratch { target.z() }
    }
}
```

### Variational Expectation Value
```noev
fn ansatz(theta: Float) -> [Qubit; 2] {
    let r = |00>
    r[0].ry(theta)
    ctrl r[0] { r[1].x() }
    mv r
}

fn energy(theta: Float) -> Float {
    let h = 0.5 * Z(0) * Z(1) + 0.5 * X(0) * X(1)
    <ansatz(theta)| h |ansatz(theta)>
}
```

### Testing with Exact State Verification
```noev
use std::debug::amplitudes
use std::testing::{assert_approx, assert_state_close}

test fn bell_state_exact() {
    let r = |+0>
    ctrl r[0] { r[1].x() }
    let inv_sqrt2 = 1.0 / (2.0).sqrt()
    let expected = [Complex(inv_sqrt2), 0.0i, 0.0i, Complex(inv_sqrt2)]
    assert_state_close(amplitudes(r), expected, 1e-9)
    let _ = mv r.measure()
}
```

## 7. CLI Workflow for Tooling and Agents

```bash
noev check --message-format=json file.nv   # NDJSON diagnostics + edits (empty stdout + exit 0 when clean)
noev check --fix file.nv                   # auto-apply unambiguous fixes (mv, mut, imports, ...)
noev check - < file.nv                     # check from stdin
noev run -e 'print(1 + 2)'                 # run inline snippet (auto-wraps in main)
noev test --message-format=json --seed 42  # deterministic JSON test results
noev test --doc file.nv                    # run ```noev examples inside /// doc comments
noev build --emit=plan --message-format=json file.nv  # JSON circuit vs shot-by-shot analysis
noev expand file.nv                        # show inferred rev, ref, and mut
noev explain N005                          # rule + wrong/fixed example for any error or topic
noev guide                                 # print this reference
noev mcp                                   # stdio MCP server exposing compiler & test tools
```

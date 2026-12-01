# Noev — Project Plan (v0.1)

> **One language. Two computing paradigms.**
>
> Noev is a statically typed hybrid classical–quantum programming language built around
> resource ownership, memory safety, and compiler-managed quantum execution. Its goal is to
> abstract the complexity of quantum computing without hiding its physical constraints,
> allowing developers to write high-level hybrid programs while the compiler manages quantum
> lifetimes, operations, and execution boundaries.

## 1. Vision

Quantum programming today means thinking in qubits, gates, circuits, measurements and
hardware-specific execution. Noev aims to be to quantum programming what C was to assembly:
a higher-level abstraction that makes quantum resources as natural to work with as classical
memory, while the compiler enforces the laws of quantum mechanics.

Long-term, Noev provides:

- Native classical–quantum hybrid data structures.
- A quantum-aware ownership and borrowing system.
- Automatic management of quantum resource lifetimes.
- Safe, compiler-assisted uncomputation.
- A unified execution model for CPUs, GPUs and QPUs.
- A compiler that optimises resource allocation and circuit construction.

The programmer describes *what* to compute; Noev handles more of *how* to execute it safely.

## 2. Core abstraction: hybrid memory

```
Noev source      classical values + quantum resources + hybrid structures
     │
Noev compiler    type checking · ownership · uncomputation · optimisation · scheduling
     │
     ├── Classical runtime   CPU/GPU execution, values, memory, control flow
     └── Quantum runtime     qubit allocation, gates, measurement, reset
```

This is **unified logical memory, not physically shared RAM**. Classical variables can hold
references to quantum resources but cannot read or copy unknown quantum states.

## 3. Syntax at a glance

The full definition is in [`spec/`](../spec/README.md). Noev keeps Rust's ownership
model (owned values, shared and exclusive references, borrow checking) but has its own
syntax, so it is not mistaken for Rust.

```noev
struct Experiment {
    angle: Float
    state: Qubit

    fn rotate(mut self) -> mut Self {
        self.state.ry(self.angle)
        mut self
    }
}

fn run(angle: Float) -> Bit {
    let mut e = Experiment { angle, state: |0> }
    e.rotate().rotate()
    mv e.state.measure()
}
```

`angle` is classical; `state` is a quantum resource. The compiler tracks both in one
structure. `measure` takes ownership of the qubit (`mv`) and yields a classical `Bit`. The
programmer never picks physical qubit locations.

| Feature                      | Syntax                                          |
| ---------------------------- | ----------------------------------------------- |
| Create qubits                | Ket literals `\|0>`, `\|+>`, `\|01>`               |
| Measurement tests            | Bras: `<1\| mv q` (Z basis), `<+\| mv q` (X basis) → `Bool` |
| Expectation values           | `<ansatz(t)\| h \|ansatz(t)>` → `Float`         |
| Gates                        | Methods `q.h().s().ry(t)`, or free `h(q)`       |
| Ownership words              | `mv x` give away, `ref x` lend to read, `mut x` lend to change |
| Implicit lending             | `ref` always; `mut` for pure quantum values (`h(q)`); classical `bump(mut n)` stays written |
| Variables                    | `let`, `let mut` (classical data only; qubits can always be acted on) |
| Methods                      | Inside the `struct`; receivers `mv self`, `ref self`, `mut self` |
| Traits                       | `trait`, `impl Trait for Type` (reserved; generics assume values may be linear) |
| Paths                        | `Type::name`, `Float::PI`                       |
| Logic                        | `and`, `or`, `not`; bitwise `& \| ^ ~`          |
| Conversions                  | `Float(n)`; lossy ones are methods (`f.round()`) |
| Statements                   | Semicolons optional                             |
| Quantum control              | `ctrl a, b { c.x() }` (no `cx`, `ccx`, …)       |
| Classical control            | `if bit { … }`                                  |
| Reversible functions         | Inferred; `rev fn` promises it; inverted with `adj q.s()` |
| Compute / use / uncompute    | `with { … } do { … }`                           |

Quantum keywords are contextual, so `adj`, `rev`, `ctrl`, `mv` remain usable as variable
names. Every shortcut stands for a written-out form, which tools can display.

## 4. Ownership model

| Classical languages                          | Noev                                                                  |
| -------------------------------------------- | --------------------------------------------------------------------- |
| Rust prevents invalid memory access          | Noev also prevents invalid quantum resource access                    |
| Values can be copied according to their type | Unknown quantum states cannot be implicitly copied (no-cloning)       |
| Memory is freed when ownership ends          | Quantum cleanup must respect state and operation semantics            |
| Functions manipulate values                  | Quantum functions distinguish reversible and irreversible effects     |
| Compiler optimises memory and CPU use        | Compiler also optimises qubit reuse, circuit depth, resource lifetimes |

Rules the v0.1 checker must enforce — each of these is a compile-time error:

```noev
let q = |0>
let copy = q           // ERROR N001: qubits cannot be copied; write `mv q`
```

```noev
let q = |0>
let result = mv q.measure()
q.x()                  // ERROR N002: use after move (q consumed by measure)
```

Also: borrow errors (`swap(a, a)`, `ctrl a { a.x() }`, references outliving their value),
qubits that go out of scope without being consumed (measured, discarded, or returned),
irreversible operations in reversible code, and classical changes not written out. The full
list, with error codes N001–N023, is in
[`spec/ownership.md`](../spec/ownership.md).

Later goal: safe automatic uncomputation, where the compiler proves temporary quantum data
can be restored without damaging retained computation. Unlike classical GC, a quantum memory
manager cannot simply discard live states.

## 5. v0.1 MVP scope

Smallest system demonstrating hybrid data structures, quantum ownership and automatic
circuit generation.

| #  | Milestone                    | Description                                                                                | Status  |
| -- | ---------------------------- | ------------------------------------------------------------------------------------------ | ------- |
| 1  | Parser                       | Read `.nv` files, build an AST                                                             | ☑ Done |
| 2  | Basic types                  | `Int`, `Float`, `Bool`, `Bit`, `Qubit`, tuples, arrays, structs                            | ☑ Done |
| 3  | Ownership checker            | Rules N001–N023 in `spec/ownership.md` (`with`/`do` reserved)                              | ☑ Done |
| 4  | Quantum IR                   | Allocation, gates, measurement, classical dependencies                                     | ☑ Done |
| 5  | Circuits                     | Closed runs that are circuits (`spec/execution.md`) compiled to ketrs circuits and OpenQASM 3 | ☑ Done |
| 6  | Execution                    | Interpreter on ketrs, circuits sampled through ketrs, `noev run` | ☑ Done |
| 7  | Expectation values           | `<ψ\| H \|ψ>` with observables, exact on ketrs where possible                               | ☑ Done |
| 8  | Backend interface            | The interpreter drives ketrs through the runtime's backend interface (`spec/runtime.md`), at circuit and gate level | ☑ Done |

**Priority:** build the type system and ownership checker (milestones 1–3) first, before any
simulator. A compiler that accepts valid quantum programs and rejects physically invalid
resource operations gives the project its technical identity from day one.

### Technology choices

| Component               | Choice                                |
| ----------------------- | ------------------------------------- |
| Compiler implementation | Rust                                  |
| Source extension        | `.nv` (provisional)                   |
| Lexer / parser          | Hand-written (recursive descent, Pratt for expressions) |
| Diagnostics             | Own renderer with source excerpts, coloured with `anstyle` (`crates/noev/src/report.rs`) |
| Type system             | Static, with linear quantum ownership |
| Export                  | OpenQASM 3; QIR later                 |
| Execution               | [`ketrs`](https://crates.io/crates/ketrs) (own simulator, source in `../ketrs`), an optional crates.io dependency behind the `ketrs` feature (on by default), behind the runtime's backend interface; Noev builds without it (`--no-default-features`) |
| Native code (after v0.1) | Cranelift and LLVM, behind one code-generation interface (`spec/runtime.md`) |
| CLI                     | `noev`, arguments parsed with `clap`  |

- **Parser:** hand-written, for speed, full control over error recovery (report several
  errors per file, not just the first), and Noev's context-sensitive lexing (kets, line
  breaks). Noev's own renderer prints diagnostics; it only runs when there are errors, so it costs
  nothing on the fast path. Ownership errors are the product, so error quality matters from
  day one.
- **Performance is a feature.** The compiler must stay fast as it grows:
  - flat data: tokens and syntax-tree nodes in contiguous arrays addressed by `u32` indices,
    spans as `u32` byte offsets, identifiers interned; no per-node heap allocation;
  - one linear pass per phase where possible, no backtracking in the parser;
  - benchmarks for each phase from the start (lexing, parsing, checking), run on large
    generated programs, so regressions are caught when they happen;
  - avoid heavy generic or macro machinery in the compiler itself, to keep its own build
    fast.
- **Execution** (`spec/execution.md`): every call runs once, and repeated closed runs that
  are circuits are compiled to a `ketrs::Circuit` and sampled with `sample_circuit`, one
  simulation for all shots (ketrs shares the work before the first mid-circuit measurement).
  Runs that are not circuits are interpreted shot by shot on a `ketrs::Statevector`. The same
  circuit builder emits OpenQASM 3, and later QIR for hardware.
- **Compilation** (`spec/runtime.md`): programs compile to native code (Cranelift or LLVM,
  swappable) linked to the Noev runtime, which sends quantum work to a backend at circuit
  level (whole jobs, as hardware takes them today) or gate level (simulators, and future
  machines that control qubits gate by gate in real time). The interpreter uses the same
  runtime interface.

## 6. Repository layout

Noev is a language project, not just a Rust crate: the language is defined by its spec and
conformance tests, and the Rust compiler is one implementation of it. The compiler is a
Cargo workspace whose crates follow compiler phases, so dependencies only point downward
(syntax never depends on the runtime) and a future language server can reuse
`noev-syntax` + `noev-sema`.

```
noev/
├── Cargo.toml                 # workspace
├── README.md
├── spec/                      # the language definition
│   ├── grammar.md             #   lexical structure and syntax (EBNF)
│   ├── types.md               #   types, linearity, literals
│   ├── ownership.md           #   ownership rules and error codes
│   ├── core.md                #   intrinsics: gates, measurement, observables, maths
│   ├── std.md                 #   standard library, with reference definitions in Noev
│   ├── runtime.md             #   code generators, the runtime and quantum backends (design)
│   ├── modules.md             #   modules, imports, visibility, packages (reserved)
│   └── interop.md             #   calling into and out of Noev (Rust, Python, and C/C++ implemented)
├── crates/
│   ├── noev-syntax/           # tokens, lexer, parser, AST, spans
│   ├── noev-sema/             # name resolution, type checker, ownership checker
│   ├── noev-ir/               # quantum IR, lowering from AST
│   ├── noev-runtime/          # Runtime C ABI, interpreter, backend interface (ketrs), OpenQASM 3 output
│   ├── noev-codegen/          # Cranelift and LLVM native code generators (optional features)
│   ├── noev-py/               # Python extension module (PyO3 / maturin) on the Rust embedding API
│   ├── noev-c/                # C and C++ embedding API (`include/noev.h`, `libnoev_c.a`)
│   └── noev/                  # CLI binary and Rust embedding library: check / build / run / export, LSP
├── editors/                   # tree-sitter-noev grammar, nvim support
├── examples/                  # bell, hybrid, energy, qft, teleport, clone
├── tests/
│   ├── ui/                    # .nv programs + expected diagnostics (compile-fail and pass)
│   └── run/                   # .nv programs + their exact expected output (deterministic by the language)
└── docs/                      # PLAN.md, design notes
```

Later, not v0.1: `std/` (the standard library as Noev source; until then it is implemented
natively, see `spec/std.md`), VS Code support in `editors/`, and the language server
(now `noev`'s `lsp` module) as its own `noev-lsp` crate.

Long-term goal: a self-hosting compiler written in Noev. The Rust implementation is the
bootstrap compiler, so keep the spec and the `tests/` suite as the authority on behaviour,
not Rust-specific details. A self-hosted compiler must pass the same suite.

CLI:

```
noev check examples/bell.nv
noev build examples/bell.nv --emit=plan
noev export examples/bell.nv -o out/
noev run   examples/bell.nv
```

## 7. First target program: Bell pair

```noev
fn bell_pair() -> (Bit, Bit) {
    let a = |+>
    let b = |0>
    ctrl a { b.x() }
    (mv a.measure(), mv b.measure())
}
```

Expected over many shots: ~50% `00`, ~50% `11`.

**First milestone:** parse this, verify ownership, generate a circuit, execute it on a
simulator. Then add a hybrid struct with a classical parameter controlling a quantum
operation (the `Experiment` example) — that demonstrates the language's core idea, not just
gate generation.

## 8. Differentiation

Prior art: [Guppy](https://docs.quantinuum.com/guppy/language_guide/ownership.html) (quantum
ownership, linear types), [Silq](https://silq.ethz.ch/) (automatic uncomputation). Noev's
contribution should not just be quantum variables or a borrow checker. Research questions:

1. **Can classical and quantum resources feel like one programming model?** Hybrid structs,
   shared function syntax, explicit but ergonomic classical↔quantum transitions.
2. **Can the compiler manage quantum lifetimes better than programmers?** Analyse where
   quantum values are created, entangled, measured, reset or safely uncomputed; minimise
   resource usage.
3. **Can the compiler optimise the complete hybrid computation?** Optimise classical
   execution, quantum operations, communication and scheduling together under hardware
   constraints.

## 9. Explicitly out of scope for now

- Automatic CPU/GPU/QPU placement
- Complex automatic uncomputation (0.5 adds `with`/`do` and release of qubits proven to be in \|0⟩ only)
- Hardware-specific optimisers
- A general-purpose standard library (0.5 adds only the classical parts that backends written
  in Noev need)

Real QPU backends, generics, explicit lifetimes, references in structs, and interop with
other languages were out of scope for v0.1; they are planned for 0.5 (§11).

## 10. Design decisions

Guiding principle for v0.1: **start strict, relax later.** Turning an error into an accepted
program never breaks existing code; the reverse does.

| Decision            | Choice                                                    | Status   |
| ------------------- | --------------------------------------------------------- | -------- |
| Parser              | Hand-written lexer and parser, diagnostics with an own renderer | Decided  |
| Simulator           | `ketrs`, driven directly from IR                          | Decided  |
| Project structure   | Language project: `spec/` + Cargo workspace (§6)          | Decided  |
| Standalone language | Own compiler and syntax; not a Rust superset or rustc fork (below) | Decided  |
| References          | Rust's model, spelled `ref`/`mut`; lexical lifetimes in v0.1 (below) | Decided  |
| Methods and traits  | Methods inside structs; traits via `impl Trait for Type` (after v0.1) | Decided  |
| Syntax              | Own syntax on Rust's ownership model (§3, `spec/`)        | Decided  |
| Shortcuts           | Implicit `ref`, implicit `mut` for pure quantum values, inferred `rev` | Decided  |
| Array indices       | Compile-time proof that indices differ and are in range (`spec/ownership.md` §10) | Decided  |
| `assert`, `unsafe`  | `assert` adds runtime-checked facts; `unsafe` trusts uncheckable claims (`release`) | Decided  |
| Execution model     | Calls run once; closed runs repeat as shots; a one-sentence rule decides circuit vs shot by shot; `circuit fn` promises it (`spec/execution.md`) | Decided  |
| Output              | `noev run` runs `main` once; output is what the program prints (`print`, `eprint`); `std::io` reserved | Decided  |
| Strings, formatting | `String` with value semantics; `{expr:spec}` interpolation checked at compile time | Decided  |
| Sampling            | `sample n { … } -> Distribution<T>` in the language, no CLI command: a block that runs `n` times, so every call still runs once where it is written | Decided  |
| Generic syntax      | Angle brackets: `Distribution<T>` | Decided  |
| Compilation         | Native code linked to a Noev runtime; code generators (Cranelift, LLVM) swappable behind the IR; QIR for export and linking (`spec/runtime.md`) | Decided  |
| Classical control   | `if`s and `while`s on measurement results become classical control in the circuit, with changed `Bit`/`Bool` variables in classical bits (ketrs `Assign`); what cannot (printing, early exits, other outside variables) runs shot by shot, reported | Decided  |
| Enums               | Variants with data, `match` that must cover every variant, ownership by moving (`match mv`) or lending; `Option` and `Result` built in until generics (0.2) | Decided  |
| Measurement bases   | `measure` is Z; `measure_in(Basis::X)` in the standard library, 0 for the +1 eigenstate; bras are its shortcut | Decided  |
| Expectation precision | `<ψ\| H \|ψ> within ε`: a standard error, default 0.01; the runtime picks the runs; backends that compute it exactly ignore it | Decided  |
| Quantum backends    | One interface, two levels: circuit (jobs) and gate (operation by operation); ketrs first | Decided  |
| Backends as libraries | A backend implements `std::backend::Backend`, in Noev, Rust or C; programs see only the capabilities its target declares, never whether it is a simulator (`spec/runtime.md` §3) | Decided  |
| Modules             | Rust's rules: glob imports, `pub(pkg)`/`pub(super)`/`pub(in path)`, a small prelude (`spec/modules.md`) | Decided  |
| C interop           | Rust's rules: arrays by reference, `extern "C" struct`, `extern "C" fn` callbacks (`spec/interop.md` §3) | Decided  |
| Unconsumed qubits   | Compile error now; goal is implicit free when provably \|0⟩ | Decided  |
| Numbers             | `Int` of any size and `Float` a 64-bit float, as Python's `int` and `float`; sized `i8`…`i64`, `u8`…`u64`, `f32`, with `f64` another name for `Float`; no implicit conversions (0.3) | Decided  |
| Complex numbers     | `Complex` (two `Float`s), with `c64` another name for it, and `c32` (two `f32`s), as `Float`/`f64` and `f32`; imaginary literals with an `i` suffix (`2.0i`, `3i`); no implicit conversions, except that literals take the type expected (0.4) | Decided  |

### References: Rust's model, Noev's spelling

Noev has Rust's references, written `ref T` and `mut T`, created with `ref x` / `mut x`, and
borrow-checked. Gates are `mut self` methods returning `mut Self`, so chaining
(`q.h().s()`) works as Rust's builder pattern does, and `let r = q.h()` stores the lend.
Reference variables stand for the value they refer to, so there is no `*`.

v0.1 uses lexical lifetimes (a stored lend lasts to the end of its block) and Rust's
elision rules for signatures. Non-lexical lifetimes come later; they only accept more
programs, so nothing breaks. Explicit lifetimes and references in structs need generics.

Differences from Rust:

- **Moves are written `mv`.** A variable only becomes unusable at a visible `mv`.
- **Qubits are linear**: they cannot be dropped (N003).
- **Implicit lending.** `ref` can always be left out, and `mut` can be left out for pure
  quantum values (`h(q)`), because a bare name can never mean a move. Classical changes stay
  written (`bump(mut n)`).
- **`let mut` is about classical data.** Qubits can always be acted on.
- **A shared `ref Qubit` means no operation is applied through it**, not that the state
  can't change: a `ctrl` control can pick up a phase (phase kickback).

History: earlier drafts had call-scoped borrows with no reference types, then Rust's exact
syntax. The current form keeps Rust's semantics with Noev's own spelling.

### Standalone, not a Rust superset

Considered: Noev as Rust plus quantum syntax, compiled through `rustc` (via a translation step
and a `rustc` driver, or a fork of `rustc`). Rejected on 2026-11-05:

- Rust's standard library and generic code assume every value can be dropped, which fights
  Noev's core guarantee that qubits must be consumed. A fork gives access to the compiler,
  not a solution: Rust itself has not settled must-move types.
- A fork would touch the most actively changing parts of `rustc` and break rust-analyzer,
  rustfmt and Clippy. The driver route rules out type-aware syntax such as implicit borrows of
  qubits.
- Noev needs full control of its semantics for reversibility, uncomputation and whole-program
  hybrid optimisation.

Noev keeps Rust's ownership model, but its syntax must be clearly its own, so it is not
mistaken for Rust.

### Unconsumed qubits: error

If a qubit is still owned at the end of its scope, that is an error (N003). The fix-it
suggests `measure(mv q)`, `discard(mv q)` (reset and release), or returning it. Rejected
alternatives:

- **Implicit discard at end of scope.** If `q` is entangled with a qubit that is kept,
  discarding it is physically a measurement, and it silently collapses the kept qubit. That
  hides the physics, which is exactly what Noev promises not to do.
- **Implicit free when the qubit is provably |0⟩.** This is the right long-term direction:
  it is the entry point to compiler-managed uncomputation (research question 2). It needs
  state analysis, so it is deferred. Because v0.1 rejects these programs, accepting them
  later breaks nothing. **This is the stated goal**: v0.1 ships the strict rule, and the
  ownership checker should track enough per-qubit state (e.g. "untouched since
  allocation") that this analysis can be added without redesign.

### Toolchain

Rust 1.99 stable (≥ 1.88, edition 2024, matching ketrs). rustup lives in
`~/.local/share/rustup` (`RUSTUP_HOME`, set by the fish config). Non-fish shells that
don't set it have no toolchain, so set `RUSTUP_HOME` when running cargo from bash.

## 11. After v0.1

Releases after the v0.1 milestones (§5), in order.

### 0.2: enums

| #  | Step                          | Description                                                          | Status  |
| -- | ----------------------------- | -------------------------------------------------------------------- | ------- |
| 1  | Enums and `match`             | `enum` with plain variants, `match` with tests and bindings, exhaustiveness | ☑ Done |
| 2  | `Basis` and `measure_in`      | The standard library's measurement in any Pauli basis                | ☑ Done |
| 3  | Variants with data            | Values and named fields; the ownership rules of `spec/ownership.md` §13 | ☑ Done |
| 4  | `Option` and `Result`         | Built-in enums until generics                                         | ☑ Done |
| 5  | Tools                         | Tree-sitter grammar, hover and go to definition for enums             | ☑ Done |

### 0.3: numbers and states

| #  | Step                          | Description                                                          | Status  |
| -- | ----------------------------- | -------------------------------------------------------------------- | ------- |
| 1  | Y-basis kets and bras         | `(+i)` and `(-i)`: a label in parentheses is one qubit               | ☑ Done |
| 2  | Type aliases                  | `type Byte = [Bit; 8]`: another name for the same type                | ☑ Done |
| 3  | Arbitrary-precision `Int`     | Never overflows; small values stay as fast as `i64`                   | ☑ Done |
| 4  | Sized numbers                 | `i8`…`i64`, `u8`…`u64`, `f32`; checked conversions; bit arrays as unsigned numbers | ☑ Done |
| 5  | `Float` as Python's `float`   | Decided: stays a 64-bit IEEE 754 float, with `f64` another name for it | ☑ Done |
| 6  | Bras of preparations          | `<bell()| mv pair`: a measurement test against any reversible preparation | ☑ Done |
| 7  | Computed labels               | `|0{b}>`, `<{bits}| mv r`: a `Bit`, `[Bit; N]` or `State` value as labels | ☑ Done |

Quantum integers (registers with reversible arithmetic, like Silq's `uint[n]`) are not part
of the language: with generics, size parameters and `rev` methods, a library can define one
(`struct QInt<const N: Int> { r: [Qubit; N] }`). Dropped from 0.5 on 2026-11-19.

### 0.4: complex numbers and amplitudes

| #  | Step                          | Description                                                          | Status  |
| -- | ----------------------------- | -------------------------------------------------------------------- | ------- |
| 1  | `Complex` and `c32`           | Types, `i` literals, arithmetic, `re` `im` `abs` `arg` `conj` `exp` `sqrt`, `Complex::polar(r, θ)` for phases, conversions as for floats, printing (`1.0+2.0i`) | ☑ Done |
| 2  | Amplitudes                    | `<φ\|ψ>` as a `Complex`, and transition values `<φ\| H \|ψ>`: exact on simulators, estimated `within ε` elsewhere (Hadamard tests) | ☑ Done |
| 3  | Gates from matrices           | A gate given as a unitary matrix of `Complex` values, checked to be unitary, decomposed for backends that need named gates | ☑ Done: one and two qubits; two-qubit matrices decomposed into controlled one-qubit matrices for circuits and `ctrl` |
| 4  | State inspection              | A simulator's amplitudes for a register, for debugging; an error on backends that cannot see the state | ☑ Done |
| 5  | Classical post-processing     | Standard-library routines on `[Complex; N]`, starting with the Fourier transform used after phase estimation | ☑ Done: `fft` and `ifft` |

### 0.5: modules, generics, native code, interop and hardware

The rest of the plan in one release. The language comes first, so the runtime ABI and the
interop APIs are shaped once, after generics; each step needs only the steps above it. As in
every release, the spec changes before the compiler (`AGENTS.md`), and every new error code
gets a compile-fail test under `tests/ui/`.

| #  | Step                          | Description                                                          | Status  |
| -- | ----------------------------- | -------------------------------------------------------------------- | ------- |
| 1  | Per-file span offsets         | Spans address a source map of several files, so diagnostics name the file; needed by modules | ☑ Done: `noev_syntax::SourceMap`; the CLI still reads one file |
| 2  | Modules and packages          | Files are modules, `use` imports, `pub` visibility, the prelude, `noev.toml` packages (`spec/modules.md`) | ☑ Done |
| 3  | Traits and generics           | `trait`, `impl Trait for Type`, generic functions and types; generic code assumes values may be linear; `Copy` and `Measure`; `Option` and `Result` become ordinary generic enums (`spec/types.md` §6) | ☑ Done |
| 4  | ~~Quantum integers~~          | Dropped on 2026-11-19: a library can define them on generics and size parameters (§11, 0.3) | Dropped |
| 4a | Operator traits               | `std::ops` (`Add`, `Sub`, `Mul`, `Div`, `Rem`, bit ops, `Neg`, `BitNot`, `…Assign`) and `std::cmp` (`Eq`, `Ord`) with parameter defaults (`Rhs = Self`) | ☑ Done |
| 4b | Arithmetic in sizes           | `[Qubit; N + 1]`, `2 * N`: linear size expressions, compared after normalising | ☑ Done: `N - 1` too, proven at least 0 at each call (N024) |
| 5  | `with`/`do` and release       | Compute–use–uncompute blocks, and automatic release of qubits proven to be in \|0⟩ (`spec/ownership.md` §8–9) | ☑ Done |
| 6  | Lifetimes                     | Non-lexical lifetimes, explicit lifetimes, references in structs     | ☑ Done |
| 7  | Runtime C ABI                 | Shaped like QIR's, with the interpreter moved onto it (`spec/runtime.md` §4) | ☑ Done |
| 8  | Cranelift code generator      | `noev build --emit=binary\|object`; compiled programs tested against the interpreter | ☑ Done |
| 9  | QIR export                    | `--emit=qir`: base profile for circuits, adaptive profile for classical control | ☑ Done |
| 10 | LLVM code generator           | Behind the same code-generation interface, optionally emitting QIR calls so programs link to QIR runtimes | ☑ Done |
| 11 | Rust embedding API            | A Rust program loads a Noev program, calls its functions and provides `extern fn`s, checked when the program is loaded; host functions can call back into the program; safe, so no `unsafe` (`spec/interop.md` §2) | ☑ Done |
| 12 | Python bindings               | On the Rust API, with PyO3 as in `ketrs-py`: Python optimisers driving Noev expectation values | ☑ Done |
| 13 | C, both ways                  | `extern "C"` imports called inside `unsafe`, arrays by reference, `extern "C" struct`, `extern "C" fn` callbacks, and a `noev.h` API for C and C++ hosts (`spec/interop.md` §3); imports use native code generation | ☑ Done |
| 14 | Inline OpenQASM               | Hardware-specific gates, inside `unsafe`                              | ☑ Done |
| 15 | Larger matrix gates           | Gates from unitary matrices on three or more qubits, decomposed as for two | ☑ Done |
| 16 | Standard library for backends | `Vec<T>`, string handling, `std::io`, `std::env`, `std::fs`, `std::net`: what a backend written in Noev needs (`spec/std.md` §5–§6) | ☑ Done |
| 17 | Targets and backends          | The `Backend` trait and `Circuit` in `std::backend`; target descriptions for every backend, ketrs included; capability checks; `--backend` on `build` and `run`; `noev target fetch`; the plug-in C ABI for backends (`spec/runtime.md` §3–5) | ☑ Done |

A backend for a real quantum computer is a package of its own, written in Noev on steps 16
and 17, not part of the compiler or the language: its jobs, queues and credentials are its
own API, which programs running on it never see.

Decisions each step needs first, from the open questions in the spec:

- Step 2: decided on 2026-11-09 to follow Rust: glob imports, `pub(pkg)`/`pub(super)`/`pub(in
  path)`, and a small prelude, so `fft`, `P`, `amplitudes` and `State` need a `use`
  (`spec/modules.md` §3, §4, §6). The package registry can wait.
- Step 6: decided on 2026-11-19. A reference names the places it borrows from
  (`ref[a, b] String`, `Window[r]`) instead of taking lifetime parameters, so there is no
  variance or HRTB; what a signature borrows from is inferred within a package, as bounds
  are, and written only on a library's `pub` functions where elision does not decide. Lends
  are live only on paths that use them again (Polonius-style, so a conditional return of a
  borrow is accepted), methods lend only the fields they use (inferred within a package), and
  arguments are evaluated before a `mut` receiver's lend starts. Self-referential structs are
  out of scope.
- Step 13: decided on 2026-11-09 to follow Rust: arrays by reference, C layout only for
  `extern "C" struct`, callbacks as `extern "C" fn` that capture nothing (`spec/interop.md` §3).
- Step 16: networking, still open. Proposed: `std::net` with sockets only, as Rust's, and
  HTTPS from a package that binds a maintained C library, so Noev never maintains TLS.
- Step 17: decided on 2026-11-09. Backends are libraries, written in Noev, Rust or C; the
  language cannot tell a simulator from a quantum computer, only which capabilities a target
  declares; job details stay in the backend's package (`spec/runtime.md` §3, §5).

Only classical values cross an interop boundary; the host never holds a qubit. Cranelift
and LLVM are optional dependencies behind features, as ketrs is, so the default build stays
fast and Noev builds without them.

### 0.6: language completeness, standard quantum library, and developer tooling

| #  | Step                           | Description                                                          | Status  |
| -- | ------------------------------ | -------------------------------------------------------------------- | ------- |
| 1  | Quantum syntax & operations    | Negative controls (`ctrl !a`), block-level `adj { … }`, non-consuming `measure_reset`, `unsafe rev fn` with custom `adj`/`ctrl`, per-monomorphisation circuit analysis | ☑ Done |
| 2  | Classical ergonomics           | Inclusive ranges (`a..=b`), `loop` / `break expr`, module-level `const`, `?` error propagation, match guards & or-patterns, `From<T>` conversions, closures & `impl Trait` (`Fn`/`FnMut`/`FnOnce`), extended const-size math & `split`/`concat` | ☑ Done |
| 3  | Collections & `std::quantum`   | `std::iter::Iterator`, `for x in iterable`, `std::collections::{Map, Set}`, `String::chars`, `Distribution::{len, outcomes, combine}`, `std::quantum` (`Oracle`, `Ansatz`, `Hamiltonian`, `qft`, `iqft`, `grover_diffuse`, `phase_oracle`, `grover_search`, `vqe_energy`, `QInt<N>`) | ☑ Done |
| 4  | CLI, formatter, docs & REPL    | `--message-format=json`, `noev new`/`init`, `noev expand`, `noev fmt`, `noev doc`, `noev repl` | ☑ Done |
| 5  | IDE & editor ecosystem         | Full `noev lsp` (completions, signature help, references, rename, code actions, inlay hints, workspace symbols, semantic tokens, formatting) and VS Code extension (`editors/vscode/`) | ☑ Done |
| 6  | Packages & hardware readiness  | Git dependencies, Cargo semver checks, `noev.lock`, parallel module loading, target real-time / `max_loop_iterations` checks, `-g` DWARF debug info | ☑ Done |

### 0.6.1: AI-agent ergonomics, `where` blocks, structured fixes, and verification tooling

| #  | Step                           | Description                                                          | Status  |
| -- | ------------------------------ | -------------------------------------------------------------------- | ------- |
| 1  | Context & docs                 | Canonical `spec/syntax.md` (published as `syntax.md` and `noev guide`), `noev explain <CODE\|TOPIC>`, minimal `AGENTS.md` in `noev new`/`init`, consistent spec examples | ☑ Done |
| 2  | Prior-aware diagnostics        | Catch Rust/Qiskit syntax (`&`/`&mut`, inherent `impl`, lifetimes `<'a>`, `!` macros, `crate::`, `cx`/`cnot`/`ccx` gates); suppress cascading `N003` ownership errors | ☑ Done |
| 3  | Structured fixes & `--fix`     | Typed `Suggestion`/`TextEdit` on `Diagnostic`, emitted in `--message-format=json`, shared with LSP code actions, and auto-applied via `noev check --fix` | ☑ Done |
| 4  | JSON, stdin, & thin MCP        | JSON output for `noev test` and `noev build --emit=plan`, stdin (`-`) and inline (`-e`) execution, thin stdio `noev mcp` server | ☑ Done |
| 5  | Quantum testing & agent evals  | `std::testing` (`assert_approx`, `assert_complex_approx`, `assert_state_close`, `assert_unitary_close`), `noev test --doc` (with host-file item scope), and `evals/` benchmark suite | ☑ Done |
| 6  | `where` equalities & blocks    | `where R == C`, `where T == Qubit`, `where R == 2 * C`, and `where ... { fn ... }` grouping blocks inside `struct`/`enum` (compiler, LSP, tree-sitter, docs) | ☑ Done |


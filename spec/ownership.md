# Ownership

Ownership rules are what Noev is for: the compiler rejects programs that would copy an
unknown quantum state, use a qubit that no longer exists, or silently throw one away. This
document defines those rules. Each rule has an error code, and each code has compile-fail
tests in `tests/ui/`.

The model is Rust's (owned values, shared and exclusive references, borrow checking), with
four differences:

1. **Linear types.** A qubit must be consumed. It cannot go out of scope silently (N003).
2. **Explicit moves.** Every move is written `mv` (§3).
3. **Implicit quantum lending.** Pure quantum values are lent for changing without writing
   `mut`; classical changes stay visible (§4).
4. **Reversible contexts.** Code that must be undoable is checked for irreversible
   operations (§7).

## 1. Places and kinds of value

A **place** is a variable, optionally followed by field accesses, tuple indices and array
indices: `q`, `e.state`, `pair.0`, `r[2]`, `self.state`.

Two places **overlap** if one is a prefix of the other (`e` and `e.state`) or they are
equal. Places with different fields, tuple indices, or constant array indices are
**disjoint** (`e.state` and `e.angle`; `r[0]` and `r[1]`). Array elements with
non-constant indices are disjoint when the compiler can prove the indices differ (§10).

Every type is in one of three kinds (see [types.md](types.md) §5):

| Kind     | Types                                         | Copy? | Drop silently? |
| -------- | --------------------------------------------- | ----- | -------------- |
| Copyable | `Int`, `Float`, `Bool`, `Bit`, `()`, `ref T`  | yes   | yes            |
| Affine   | `mut T`                                       | no    | yes            |
| Linear   | `Qubit`, and anything containing one          | no    | **no**         |

References are never linear, even to a qubit: dropping a reference gives up access, not
the qubit.

A type is **pure quantum** if it contains qubits and no classical data: `Qubit`,
`[Qubit; N]`, tuples of those, and structs whose fields are all pure quantum.

## 2. Mutability

`let` and `let mut` control **classical** data:

- Reassigning a variable, or changing any classical data in it, needs `let mut`.
- Lending a place with `mut` needs `let mut`, unless the place is pure quantum.
- Quantum state can always be changed by gates. A qubit's state is not a value the program
  can see, so "immutable qubit" would mean nothing. `let q = |0>` followed by `q.h()` is
  fine.

```noev
let e = Experiment::new(0.5)
e.state.h()             // ok: `e.state` is pure quantum
e.angle = 1.0           // error[N015]: `e` is not declared `let mut`
e.rotate()              // error[N015]: `rotate` takes `mut self`, and `e` has classical data
```

## 3. Moves: `mv`

**Every move is written `mv`, and nothing else moves.** A variable can only become unusable
at a visible `mv`.

A value moves when it is:

- used to initialise or assign a variable: `let b = mv a`
- passed to a parameter of owned type: `measure(mv q)`, `consume(mv e)`
- used as a `mv self` receiver: `mv q.measure()`, `mv e.finish()`
- put into a struct, tuple or array: `Pair { a: mv q, b: mv r }`, `(mv q, mv r)`
- returned: `return mv q`, or a block's final expression `mv q`

For linear and affine values, `mv` is required at these points. For copyable values it is
optional and means the same thing: the variable ends here, and the value is handed over
without a copy. Using it afterwards is an error (N002). Without `mv`, copyable values are
copied.

Fresh values (ket literals, call results, struct literals) are not places, so they need no
`mv`: `let q = |0>`, `let b = mv q.measure()`.

## 4. Lending: `ref` and `mut`

`ref place` lends a place to be read; `mut place` lends it to be changed. While a `ref` is
in use, nothing may change the place. While a `mut` is in use, the place may not be used in
any other way (§5).

Where the expected type is a reference, the compiler lends implicitly in two cases:

| Expected type | Argument `x` of type `T`           | Implicit?                         |
| ------------- | ---------------------------------- | --------------------------------- |
| `ref T`       | any `T`                            | yes: `describe(e)` means `describe(ref e)` |
| `mut T`       | pure quantum `T`                   | yes: `h(q)` means `h(mut q)`      |
| `mut T`       | `T` containing classical data      | **no**: write `bump(mut count)` (N016) |

Method receivers are always lent implicitly (`e.rotate()`), except `mv self`, which needs
`mv`.

These shortcuts are always unambiguous, because moves are always written `mv`: a bare name
can never mean a move. Writing `ref` or `mut` where it could be left out is allowed.

A variable holding a reference stands for the value it refers to. `n += 1` with
`n: mut Int` changes the caller's integer, and `r.x()` with `r: mut Qubit` acts on the
caller's qubit. To lend a reference on, use `ref r` or `mut r` (or nothing, under the rules
above).

**Shared references to qubits.** All gates need `mut Qubit`. A `ref Qubit` allows reading
classical data beside it and using the qubit as a `ctrl` control (§6), but no gates and no
measurement. "No operation is applied *through* this reference" is what `ref` guarantees, not
"this qubit's state cannot change": under `ctrl`, a control can pick up a relative phase
(phase kickback).

## 5. How long a lend lasts

**Non-lexical, path-sensitive lifetimes.** A lend held by a variable lasts only on execution
paths that use the variable again (before it is overwritten or leaves scope). Once a reference
variable has no remaining uses on a path, the place it borrowed from is free again — including
after a conditional early return of a borrow:

```noev
fn pick(a: mut Qubit, b: mut Qubit, flag: Bool) -> mut Qubit {
    let r = mut a
    if flag {
        return r            // `r` is used on this path
    }
    a.h()                   // ok: `r` is not used on this path, so `a` is free again
    mut b
}
```

**Two-phase receiver lends.** When a method takes `mut self` on a place, its call arguments
are evaluated before the receiver's `mut` lend starts, so `c.add(c.get())` and
`e.rotate_by(e.angle)` are allowed when the argument does not keep lending `c` or `e`.

**Field-level method lends.** Within a package, the compiler infers which fields of `self`
each method reads or mutates, so calling a method only lends the fields it actually uses
(`ctrl p.a { p.flip_b() }`, or holding `p.a_mut()` and `p.b_mut()` at the same time). Across
packages, a method lends `self` as a whole unless its return type names a field
(`mut[self.a] Qubit`).

**References in structs and place-based borrow annotations.** Structs and enums may store
references (`struct Window { q: ref Qubit }`) without lifetime parameters. When a function
returns a reference or a value containing references, it can name the parameter places it
borrows from in brackets — `ref[a, b] String`, `mut[self.state] Qubit`, `Window[r]`:

```noev
struct Window {
    q: ref Qubit
    tag: Int
}

pub fn view(r: ref [Qubit; 4]) -> Window[r] {
    Window { q: ref r[0], tag: 0 }
}

pub fn longer(a: ref String, b: ref String, pick_a: Bool) -> ref[a, b] String {
    if pick_a { a } else { b }
}
```

- **Within a package**, what a function's return value borrows from is inferred from its body
  (following calls), so `[…]` only needs to be written to make a promise checked against the
  body (returning a borrow from a place not listed is N008).
- **Elision** applies when `[…]` is omitted on a library's `pub` function or a trait
  function: a returned borrow borrows from `self` if there is a receiver, otherwise from the
  single parameter whose type holds a reference. Where elision does not decide (such as two
  reference parameters and no `self`), a library's `pub` function or trait signature must name
  the sources in `[…]`.
- Self-referential structs are not permitted.

## 6. Rules

### N001: move without `mv`

```noev
let a = |0>
let b = a               // error[N001]: qubits cannot be copied
                        //   help: write `let b = mv a` to move it
```

Applies to every move point in §3. A value of a generic type `T` is treated like a qubit
unless `T: Copy`; within a package, a function whose bounds are not written infers `T: Copy`
from a copy instead, and the error moves to a call that gives it a type that is not
copyable ([types.md](types.md) §6). The same goes for any rule a `Copy` value would meet,
such as N010 and N013.

### N002: use after move

```noev
let q = |0>
let b = mv q.measure()
q.x()                   // error[N002]: `q` was moved by `measure` on line 2
```

Applies to any use of a place that overlaps a moved place.

### N003: linear value not consumed

```noev
fn f() {
    let q = |+>
    q.h()
}                       // error[N003]: `q` is still owned when it goes out of scope
                        //   help: measure it with `mv q.measure()`, release it with
                        //   `mv q.discard()`, or return it
```

At the end of every scope, and at every `return` and `break`, each linear place owned by
that scope must have been moved, unless it is proven to be in \|0⟩ (§9), in which case it
is released automatically. A qubit is consumed by `measure`, `discard`, moving it into
something that is itself consumed, or returning it. Discarding a linear value as a block's
unused final expression is also N003 unless it is proven \|0⟩, and so is binding one to `_`,
alone or inside a tuple or array pattern (`let [a, _] = mv pair`). Dropping a value of a
generic type `T` infers `T: Copy` where a copy would (N001).

There is never an implicit measure or discard. If `q` is entangled with a qubit the program
keeps, discarding `q` acts as a measurement and collapses the kept qubit. The programmer has
to see that happen.

### N004: `mv` where a reference is expected

```noev
h(mv q)                 // error[N004]: `h` lends its argument; remove `mv`
```

### N005: conflicting lends

```noev
swap(a, a)              // error[N005]: `a` is lent for changing twice

let r = q.h()           // r lends q until the end of the block
q.s()                   // error[N005]: `q` is already lent to `r`
```

A place may have either one `mut` lend or any number of `ref` lends in use at a time, and
overlapping places count as the same place. `swap(e.a, e.b)` is fine because the fields
are disjoint. `ctrl` controls are `ref` lends for the duration of the block (§8).

### N006: move while lent

```noev
let r = ref q
let b = mv q.measure()  // error[N006]: `q` is moved while lent to `r`
```

### N007: move out of a reference

```noev
fn bad(q: mut Qubit) -> Bit {
    mv q.measure()      // error[N007]: cannot move the qubit out of `q`, a reference
}                       //   help: take ownership with `q: Qubit`
```

A reference gives access, not ownership, so nothing reachable through it can be moved. This
also covers chains ending in a consuming call, such as `q.h().measure()`, since `h` returns
`mut Qubit`.

### N008: reference outlives its value

```noev
fn make() -> mut Qubit {
    let q = |0>
    mut q               // error[N008]: `q` is dropped at the end of `make`
}
```

### N009: moved in only some branches

```noev
let q = |+>
if flag { mv q.discard() }
                        // error[N009]: `q` is moved when `flag` is true but not otherwise
```

After an `if`, every linear place must be moved in all branches or in none. An `if` without
`else` counts as having an empty `else`. Otherwise the program could not know whether the
qubit still needs consuming.

The right operand of `and` and `or` only runs when the left one does not decide the result,
so it counts as a branch too:

```noev
let q = |0>
let both = flag and <1| mv q
                        // error[N009]: `q` is only moved when the right side of `and` runs
                        //   help: measure it first, in its own `let`
```

### N010: moved inside a loop

```noev
let q = |0>
for i in 0..3 { mv q.discard() }    // error[N010]: `q` would be moved on every iteration
```

### N011: partially moved value used as a whole

```noev
let mut e = Experiment::new(0.5)
let b = mv e.state.measure()
let a = e.angle         // ok: `angle` was not moved
e.rotate()              // error[N011]: `e.state` was moved, so `e` cannot be used as a whole
```

Moving a field leaves the other fields usable one by one. If every remaining field is
copyable, the value no longer needs consuming (N003 does not apply).

### N012: moving an array element with a non-constant index

```noev
let r = |000>
let b = mv r[i].measure()   // error[N012]: cannot move out of `r[i]` with a non-constant index
```

The checker must know which elements are gone, so elements can only be moved with constant
indices. Lending with any index is fine.

### N015: change without `let mut`

See §2. Applies to assignment, compound assignment, and `mut` lends of places containing
classical data.

### N016: classical value lent for changing without `mut`

```noev
fn bump(n: mut Int) { n += 1 }
bump(count)             // error[N016]: `bump` changes `count`; write `bump(mut count)`
```

## 7. Reversible contexts

The body of a reversible function, the body of a `ctrl` block, and the `with` block of
`with`/`do` are reversible contexts. Code in them must be undoable, so the compiler can
control it, invert it with `adj`, and uncompute it.

**A function is reversible if its body satisfies the rules below.** The compiler infers this;
nothing needs to be written. Declaring `rev fn` turns the inference into a promise: the
compiler reports N013 inside the function if its body stops being reversible, rather than at
some distant caller. A function is reversible by inference anywhere in its own package; other
packages can use it as reversible only if it states `rev` ([modules.md](modules.md) §5).

### N013: irreversible operation in a reversible context

```noev
rev fn bad(q: mut Qubit) -> Bit {
    mv q.measure()      // error[N013]: `measure` is not reversible
}

fn coin(q: mut Qubit) { q.reset() }
ctrl a { coin(b) }      // error[N013]: `coin` is not reversible
                        //   note: it calls `reset` on line 1
```

In a reversible context, these are not allowed:

- calls to `measure`, `reset`, `discard`, or any function that is not reversible;
- ket literals (allocating qubits), except in a `with` block;
- moving a linear value, except a local declared inside the same `with` block;
- assignment to a variable declared outside the context.

Allowed: gates, calls to reversible functions (including purely classical ones, which are
trivially reversible), nested `ctrl`, `adj`, `with`/`do` (when its `do` block is also
reversible), `let` bindings and assignments of variables declared inside the context, `if`
and `while`, and `for` loops over classical ranges.

Classical control flow is safe here because nothing in a reversible context can depend on a
measurement: every classical value is determined by the inputs, so undoing the code can
recompute it and replay the quantum operations in reverse.

### N014: `adj` on something that is not reversible

```noev
adj q.measure()         // error[N014]: only reversible functions can be inverted
```

`adj f(args)` runs `f` backwards: its operations in reverse order, each inverted. `adj { … }`
inverts an entire reversible block the same way: its body is a reversible context (N013), and
its operations execute in reverse order, each inverted. Loops run in reverse.

## 8. Quantum control

```noev
ctrl a, b { c.x(); d.h() }
```

The controls are `ref`-lent for the duration of the block. Inside it, they cannot be lent
for changing or moved, so applying a gate to a control is N005:

```noev
ctrl a { a.x() }        // error[N005]: `a` is a control of this block
ctrl r { r[0].x() }     // error[N005]: `r[0]` overlaps the control `r`
```

A nested `ctrl` may add further controls (`ctrl a { ctrl b { … } }`). A control may be any
pure quantum value (a qubit, an array or tuple of qubits, a struct of qubits) or a reference
to one; every qubit in it is a control. So `ctrl r { t.x() }` with `r: [Qubit; 3]` is a
multi-controlled X. The body is a reversible context (§7).

### `with` / `do`

```noev
with { majority(a, b, c) }
do   { ctrl c { out.x() } }
```

Runs the `with` block, then the `do` block, then the inverse of the `with` block.

- The `with` block is a reversible context (§7) that may allocate qubits (ancillas) and move
  locals declared inside it. Its variables stay in scope in the `do` block.
- During `do`, every linear place that `with` allocated, acted on, or read (`ref`/`ctrl`) is
  `ref`-lent (usable only as a control): mutating one in `do` is N005 and moving one is N006.
  This guarantees the inverse sees the same inputs and restores the state.
- `return`, `break` and `continue` cannot leave `with` or `do`.
- The value of `with { … } do { … }` is the value of the `do` block; it cannot return a
  reference to a local declared in `with` (N008).
- After `do`, the inverse of `with` runs and every qubit allocated in `with` is released
  automatically. On simulators, `release` checks that each released qubit really returned to
  \|0⟩ (§11).
- `with`/`do` is itself reversible when its `do` block is, so it can appear in a `rev fn`,
  under `ctrl`, or inside `adj`. Under an enclosing `ctrl`, only the `do` block needs the
  enclosing controls, since $U^\dagger (\text{ctrl } V) U = \text{ctrl}(U^\dagger V U)$.

## 9. Automatic release

A linear value whose remaining qubits are **proven to be in \|0⟩** is released automatically
when it goes out of scope (at the end of a block, `return`, or `break`), when bound to `_`,
or when discarded as an unused expression, without triggering N003:

- a freshly created `|0>` (or `|00…>`, `[|0>; N]`, or a tuple, array, struct or enum built
  solely from proven-\|0⟩ qubits) that has not been acted on (`mut`-lent);
- a `Qubit` immediately after `q.reset()`, before any further gate acts on it;
- qubits allocated in a `with` block, restored by its inverse (§8).

Any `mut` lend other than `reset` on a whole `Qubit` clears the proof; `ref` lends (including
`ctrl`) preserve it, since a \|0⟩ control is left unchanged. Values not proven to be in \|0⟩
(such as `|+>`, `|1>`, or any qubit acted on by a gate) still require explicit consumption
(N003). `discard` and `unsafe { mv q.release() }` stay available.

## 10. Array indices

Quantum code constantly acts on several elements of one array at once (`r[i]` and
`r[i + 1]` in a ladder, `r[i]` and `r[j]` in a QFT). Whenever two lends of the same array are
in use together (N005), the compiler must prove their indices differ. It does this at compile
time, with no runtime checks.

### Index facts

Each index is put in linear form: a sum of integer variables times constants, plus a
constant (`2*i + 1`, `j - 1`, `n - 1 - i`). A size parameter `N` (`const N: Int`, see
[types.md](types.md) §6) is a variable too, whose value each copy of the function fixes.
Indices outside this form (`r[f(i)]`, `r[i * j]`, `r[N / 2]`) cannot be compared, except
with an identical expression.

The compiler knows these facts at each point in the program:

- **Loop bounds.** Inside `for v in a..b`, `a ≤ v` and `v ≤ b - 1`, where `a` and `b` are
  their values when the loop started. Loop variables cannot be assigned, and loop bounds are
  evaluated once, so these facts hold for the whole body.
- **Array lengths.** Indices into `[T; N]` lie in `0..N` (enforced by the bounds rule below).
- **`if` conditions.** Inside the `then` block of `if c`, the comparisons in `c` hold (and in
  the `else` block, their negation when `c` is a single comparison). Comparisons combined
  with `and` each hold.
- **`assert`.** After `assert c`, the comparisons in `c` hold. `assert` is checked at
  runtime: if it fails, the program stops with an error before the code after it runs.

Only comparisons between linear-form expressions (`==`, `!=`, `<`, `<=`, `>`, `>=`) become
facts. A fact stops holding when any variable in it is assigned.

### Proving two indices differ

For indices `x` and `y`, the compiler takes `d = x - y` and:

1. if `d` is a non-zero constant, they differ (`r[i]` and `r[i + 1]`; `r[2*i]` and
   `r[2*i + 1]`);
2. otherwise, if `d` has the form `v - w + c` (or `v + c`), it uses the facts to bound `d`,
   by shortest paths over the difference constraints (the standard technique for removing
   bounds checks). If `d ≥ 1` or `d ≤ -1` follows, they differ;
3. otherwise, if a fact `x != y` (or `y != x`) holds for these exact linear forms, they
   differ;
4. otherwise, they are not proven different: error N017.

```noev
for i in 0..n-1 { ctrl r[i] { r[i + 1].x() } }                          // ok: differ by 1
for i in 0..n/2 { swap(r[2*i], r[2*i + 1]) }                             // ok: differ by 1
for i in 0..n { for j in i+1..n { ctrl r[j] { r[i].p(angle(i, j)) } } }  // ok: j ≥ i + 1
```

### N017: indices not proven different

```noev
for i in 0..n { swap(r[i], r[n - 1 - i]) }
                        // error[N017]: cannot prove `r[i]` and `r[n - 1 - i]` are different
                        //   note: they are equal when i = (n - 1) / 2
                        //   help: loop over `0..n/2` instead
```

The error shows both indices, and a value where they coincide when one is easy to find. When
the programmer knows more than the compiler, an `assert` or `if` supplies the fact:

```noev
for i in 0..n {
    if i != n - 1 - i { swap(r[i], r[n - 1 - i]) }    // ok: fact from the condition
}
```

This analysis only concerns lending. Moving an element still requires a constant index
(N012).

### Bounds

The same facts prove that indices are in range. Each variable's range comes from the facts,
and the index's range follows from its linear form by interval arithmetic: with `i` in
`0..3`, `2*i + 1` lies between 1 and 5. Indexing a qubit array (or any array
containing qubits) must be proven in range at compile time; otherwise it is N018. In an
array of length `N`, a size parameter, an index is in range when the facts prove it at
least 0 and less than `N`, as differences: `for i in 0..N - 1` proves `i + 1 < N`, and
`r[0]` needs `assert 0 < N`, since `N` can be 0. A size is never negative, and a length that
is a sum of sizes is used as its sum: in `[Qubit; N + 1]`, `r[N]` is in range. Indexing a
purely classical array that cannot be proven in range gets a runtime check instead (see
[types.md](types.md) §2).

### N018: qubit index not proven in range

```noev
let r = |0000>
for i in 0..4 { ctrl r[i] { r[i + 1].x() } }
                        // error[N018]: `i + 1` can be 4, outside `r` (length 4)
                        //   help: loop over `0..3`, or `assert i + 1 < 4`
```

A runtime out-of-range failure halfway through a circuit, with qubits entangled, is as bad
as an ownership failure, so it is ruled out at compile time.

### N024: size not proven at least 0

A size that subtracts, such as `N - 1` in `[Qubit; N - 1]`, exists only when it is at least
0 ([types.md](types.md) §6). A function whose signature has one may assume it, as a fact for
its indices and calls; each call must prove it for the sizes it gives, from the facts where it
is (an `assert`, a loop, or its own signature), and so must `[x; N - 1]`:

```noev
fn drop_top<const N: Int>(r: [Qubit; N]) -> [Qubit; N - 1] { … }

fn f(r: [Qubit; 0]) { drop_top(mv r) }      // error[N024]: `drop_top` needs `N - 1` to be at
                                            //   least 0, but here it is -1
fn g<const N: Int>(r: [Qubit; N]) {
    drop_top(mv r)                          // error[N024]: … which is not proven here
}
fn h<const N: Int>(r: [Qubit; N]) {
    assert 1 <= N
    drop_top(mv r)                          // fine
}
```

### `while`-condition facts and array splitting

- **Loop conditions:** Facts established by a `while` condition (such as `while 0 <= i and i < N`)
  hold at the start of every iteration of its body, just as `if` conditions do, until a variable
  they mention is reassigned. Facts from before a `while` or `loop` that mention a variable
  mutated in the loop body are dropped inside the loop.
- **Splitting and concatenating arrays:** The prelude functions `split::<K>(a)` (splitting
  `[T; N]` into `([T; K], [T; N - K])`, with `N - K ≥ 0` checked by N024) and `concat(a, b)`
  / `a.concat(b)` (joining `[T; N]` and `[T; M]` into `[T; N + M]`) rearrange fixed-size
  arrays—including `[Qubit; N]`—without runtime overhead, enabling disjoint work on halves
  of a register.

## 11. Unsafe

`assert` covers claims that can be checked at runtime. `unsafe` is for claims that cannot be
checked at all:

> Inside `unsafe`, the compiler trusts a claim it cannot verify. If the claim is false, the
> program still runs, but its **physical results may be wrong**.

Noev has no raw memory, so unlike Rust, `unsafe` never leads to undefined behaviour in the
memory sense. What it risks is a wrong quantum computation.

### Unsafe operations

| Operation                    | Claim                             |
| ---------------------------- | --------------------------------- |
| `q.release()`                | `q` is in \|0⟩, so it can be released without a reset |
| Calling an `unsafe fn`       | Whatever that function documents  |
| `unsafe rev fn` (with optional `adj = inv`, `ctrl = cfn`) | The net operation is unitary/reversible and `inv` / `cfn` implement its adjoint / single-control variant |
| Calling C functions and inline OpenQASM ([interop.md](interop.md)) | They behave as declared |

An `unsafe rev fn` vouches that its body implements a logically reversible unitary (for
example, measurement-based uncomputation or inline OpenQASM), so N013 does not reject
irreversible operations inside its body while callers still require `unsafe` (N019) and may
use it inside reversible contexts (`rev fn`, `adj`, `with`/`do`). It may optionally specify
custom adjoint and single-control implementations after the signature:

```noev
fn my_u_adj(q: mut Qubit) { adj q.s() }
fn my_u_ctrl(c: ref Qubit, q: mut Qubit) { ctrl c { q.s() } }

unsafe rev fn my_u(q: mut Qubit) adj = my_u_adj, ctrl = my_u_ctrl {
    q.s()
}
```

When `adj my_u(q)` is called, the compiler invokes `my_u_adj(q)` directly instead of
mechanically reversing `my_u`'s gates; when `my_u(q)` is called under a single positive
control `ctrl c { unsafe { my_u(q) } }`, it invokes `my_u_ctrl(ref c, q)`. Explicit
physical qubit selection remains reserved for target-specific hardware backends.

`release` exists because a reset costs time and adds errors on hardware. When the compiler
can prove a qubit is back in \|0⟩ (§9), it releases it automatically; `release` covers
the cases the compiler cannot prove statically.

**Backends that can, check unsafe claims.** On a backend that can check it, such as a simulator
([runtime.md](runtime.md) §3), `release` checks that the qubit really is in \|0⟩ and reports
an error if not. Other backends trust the claim. So unsafe code can be tested.

### What `unsafe` never allows

These are facts about the physics or about ownership, so there is no claim to vouch for:

- copying a qubit (N001);
- using a value after it is moved (N002);
- dropping a qubit without consuming it (N003); `release` is itself a consuming call;
- two lends of the same qubit for changing at once (N005, N017).

All other rules apply unchanged inside `unsafe`.

### N019: unsafe operation outside `unsafe`

```noev
mv q.release()          // error[N019]: `release` is unsafe: it trusts that `q` is in |0⟩
                        //   help: use `mv q.discard()`, which resets first, or wrap in `unsafe { … }`
```

`unsafe fn` declares a function whose callers must uphold a claim; calling it outside
`unsafe` is N019. The body of an `unsafe fn` is not itself an `unsafe` block; unsafe
operations inside it still need one, so each claim is visible where it is made.

## 12. Bras and preparations

A measurement test `<s| x` consumes `x` like `measure`: a place needs `mv` (N001), and it is
not allowed in a reversible context (N013).

An expectation value `<ψ| H |ψ>` runs the preparation `ψ` as many times as the estimate
needs, each time creating and consuming its qubits internally. So `ψ` must be repeatable:

### N020: a repeated run is not repeatable

```noev
let q = |+>
let e = <prep(q)| Z(0) |prep(q)>     // error[N020]: `prep` is run many times, but `q` exists once
                                     //   help: create the qubits inside `prep`
```

The arguments of a preparation must be classical (copyable) values: no qubits, no `mv`, and
no `mut` lends. A ket literal is always repeatable. Expectation values are not allowed in a
reversible context (N013).

A measurement test can hold a preparation too: `<bell()| mv pair` measures `pair` and is
`true` when it was found in the state `bell()` prepares, with probability |⟨ψ|x⟩|² as for a
ket's labels ([types.md](types.md) §3). The compiler undoes the preparation on `x`, applying
its operations in reverse order, each inverted, and then tests every qubit for \|0⟩. So the
preparation must be **reversible apart from creating its qubits**: it may create qubits with
kets and move them out, but otherwise only do what a reversible function may (§7), and call
only reversible functions or other such preparations. Its arguments are classical, as for an
expectation value (N020), and it must give a `Qubit` or `[Qubit; N]`, the type of `x`.

### N023: a bra's preparation is not reversible

```noev
fn noisy() -> Qubit {
    let q = |0>
    let coin = |+>
    if mv coin.measure() == 1 { q.x() }
    mv q
}

let hit = <noisy()| mv q     // error[N023]: `noisy` cannot be undone: it measures qubits
```

The same rule holds for the block of `sample` ([execution.md](execution.md) §3), which runs
many times. Each run is given a copy of the classical values it reads from the code around
it, so it may read them, but not use qubits from outside it, change outside variables, or
lend them `mut`:

```noev
let q = |+>
let mut total = 0
let d = sample 100 {
    q.h()              // error[N020]: `sample` runs this many times, but it uses `q`, from outside the run
    total += 1         // error[N020]: … it changes `total`, from outside the run
    total
}
```

References from outside are not allowed either, since each run is separate. Inside the
block, the usual rules apply: qubits it creates are consumed in it or are its result, which
is measured. `return`, `break` and `continue` cannot leave the block. `sample` is not allowed
in a reversible context (N013).

## 13. Enums and `match`

An enum holding a qubit is linear like a struct holding one ([types.md](types.md) §5), and
`match` is how its data comes out. The words that say what happens to a place say what
happens to the value being matched:

- **`match mv o`** moves `o` into the match. Each arm's pattern takes the parts it names:
  they are the arm's own variables, and must be consumed in it (N003), as any variable must
  by the end of its scope. A `_` that would throw away qubits is N003, as in `let`.
- **`match o`**, without a word, reads `o` when its type is copyable, and otherwise lends it
  (`ref`): names in the patterns are references to the parts, and moving out of them is
  N007. **`match mut o`** lends it to be changed. Patterns that only test (`_`, literals,
  variants without data) take nothing.
- **Arms are branches.** A place from outside moved in some arms but not others is N009, and
  qubits created in an arm must be consumed in it.

```noev
fn use_spare(spare: Option<Qubit>) -> Bit {
    match mv spare {
        Some(q) => mv q.measure(),          // q is this arm's; measuring consumes it
        None => 0,
    }
}

fn spare_is_set(spare: ref Option<Qubit>) -> Bool {
    match spare {                           // lent: nothing is moved
        Some(_) => true,
        None => false,
    }
}
```

A `match` is not allowed to leave any variant out ([grammar.md](grammar.md) §2), so a
linear value's every case is handled, and its qubits consumed, on every path.

- **Or-patterns (`A | B`)** match if any alternative fits; every alternative must bind the
  same names with the same types.
- **Match guards (`pat if cond => body`)** run `cond` (a `Bool` or `Bit`) when `pat` matches;
  if `cond` is false, matching continues with the next arm. Guards may not move linear values
  (since a failing guard leaves the scrutinee for later arms), and guarded arms do not count
  toward exhaustiveness.

## 14. Error code index

| Code | Error                                              |
| ---- | -------------------------------------------------- |
| N001 | Move without `mv`                                  |
| N002 | Use after move                                     |
| N003 | Linear value not consumed                          |
| N004 | `mv` where a reference is expected                 |
| N005 | Conflicting lends (including `ctrl` controls)      |
| N006 | Move while lent                                    |
| N007 | Move out of a reference                            |
| N008 | Reference outlives its value                       |
| N009 | Moved in only some branches                        |
| N010 | Moved inside a loop                                |
| N011 | Partially moved value used as a whole              |
| N012 | Moving an array element with a non-constant index  |
| N013 | Irreversible operation in a reversible context     |
| N014 | `adj` on something that is not reversible          |
| N015 | Change without `let mut`                           |
| N016 | Classical value lent for changing without `mut`    |
| N017 | Indices not proven different                       |
| N018 | Qubit index not proven in range                    |
| N019 | Unsafe operation outside `unsafe`                  |
| N020 | A repeated run is not repeatable                   |
| N021 | A `circuit fn` is not a circuit ([execution.md](execution.md) §4) |
| N022 | A repeated run prints ([execution.md](execution.md) §3) |
| N023 | A bra's preparation is not reversible (§12)        |
| N024 | A size that subtracts is not proven at least 0 (§10) |

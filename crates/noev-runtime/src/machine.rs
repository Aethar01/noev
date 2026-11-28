//! Runs IR, driving the quantum runtime through its C ABI ([`crate::cabi`]).
//!
//! One [`Machine`] runs one shot. All quantum state — qubit allocation and reuse, `ctrl`
//! stacks, `adj` and `with`/`do` recording, gate dispatch, measurement, state inspection and
//! output — lives inside [`NoevRuntime`] and is called through the `extern "C"` functions in
//! [`crate::cabi`], so interpreted and compiled programs share the exact same runtime.

use noev_ir::ir::*;
use noev_sema::prelude::{DistMethod, FloatConst, Gate, Math, Pauli as IrPauli};
use noev_sema::{Ty, TyKind};
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

use std::cell::RefCell;
use std::rc::Rc;

use crate::backend::{Backend, BackendError, Condition, Instruction, Op};
use crate::cabi::{
    self, NoevComplex, NoevPauliFactor, NoevPauliTerm, NoevQubit, NoevResult, NoevRuntime,
};
pub use crate::cabi::{Mode, Output, Recording, RuntimeError};
use crate::format;
use crate::host::{HostCallContext, HostTable};
use crate::int::Int;
use crate::sized;
use crate::value::{Observable, Pauli, Pointer, Value};

type Result<T> = std::result::Result<T, RuntimeError>;

/// The standard error of an estimated expectation value without `within` (`spec/types.md`
/// §3).
const DEFAULT_PRECISION: f64 = 0.01;

/// The most runs one expectation value may take, so a tiny precision fails clearly instead of
/// running for ever.
const MAX_RUNS: f64 = 1e9;

/// How many runs give a standard error of at most `precision` for a sum of ±1 averages whose
/// coefficients sum to `weight` in absolute value, when this part of it has `part`: with
/// `part × weight / precision²` runs per part, the variances add up to `precision²`.
fn runs_for(part: f64, weight: f64, precision: f64) -> Result<usize> {
    let runs = (part * weight / (precision * precision)).ceil().max(1.0);
    if runs > MAX_RUNS {
        return Err(RuntimeError::new(format!(
            "an expectation value within {precision} would take {runs:.0} runs; ask for less precision"
        )));
    }
    Ok(runs as usize)
}

impl Machine<'_> {
    /// The result of a repeated run: reused when re-running `main`'s classical code for its
    /// outcome, otherwise computed by `compute` (and kept, while recording `main`).
    fn repeated_run(&mut self, compute: impl FnOnce(&mut Self) -> Result<Value>) -> Result<Value> {
        let replaying = matches!(
            &self.rt.mode,
            Mode::Build(Recording {
                known: Some(_),
                runs: Some(_),
                ..
            })
        );
        if replaying
            && let Mode::Build(Recording {
                runs: Some(runs), ..
            }) = &mut self.rt.mode
        {
            return runs
                .pop_front()
                .ok_or_else(|| RuntimeError::new("`main` started a run it did not start before"));
        }
        let value = compute(self)?;
        if let Mode::Build(Recording {
            runs: Some(runs), ..
        }) = &mut self.rt.mode
        {
            runs.push_back(value.clone());
        }
        Ok(value)
    }
}

/// The state of one run of a program.
pub struct Machine<'p> {
    program: &'p Program,
    backend: &'p dyn Backend,
    hosts: Option<Rc<HostTable<'p>>>,
    /// The runtime C ABI instance driving quantum operations, recording, PRNG and output.
    rt: NoevRuntime,
    frames: Vec<Vec<Value>>,
}

impl<'p> Machine<'p> {
    /// A machine with no qubits, running on `backend`.
    pub fn new(program: &'p Program, backend: &'p dyn Backend, seed: u64) -> Self {
        // SAFETY: `Machine<'p>` borrows `backend` for `'p` and drops `rt` before `'p` ends.
        let rt = unsafe { NoevRuntime::new_borrowed(backend, seed) };
        Machine {
            program,
            backend,
            hosts: None,
            rt,
            frames: Vec::new(),
        }
    }

    /// Provides host implementations for the program's `extern fn` declarations.
    pub fn with_hosts(mut self, hosts: Rc<HostTable<'p>>) -> Self {
        self.hosts = Some(hosts);
        self
    }

    pub(crate) fn with_opt_hosts(mut self, hosts: Option<&Rc<HostTable<'p>>>) -> Self {
        if let Some(hosts) = hosts {
            self.hosts = Some(hosts.clone());
        }
        self
    }

    /// A machine in `mode`.
    pub fn with_mode(mut self, mode: Mode) -> Self {
        self.rt.set_mode(mode);
        self
    }

    /// Sends the program's output to `output`.
    pub fn with_output(mut self, output: Rc<RefCell<Output>>) -> Self {
        self.rt.set_output(output);
        self
    }

    /// Takes the runtime's mode, replacing it with [`Mode::Simulate`].
    pub fn take_mode(&mut self) -> Mode {
        std::mem::take(&mut self.rt.mode)
    }

    /// Whether, while recording, an operation needed a measurement result's actual value.
    pub fn needs_values(&self) -> bool {
        self.rt.needs_values.get()
    }

    /// Whether anything has been measured, so later shots could behave differently.
    pub fn measured(&self) -> bool {
        unsafe { cabi::noev_rt_measured(&self.rt) }
    }

    /// Measures every qubit in `value`, replacing each with its `Bit`. This is how returned
    /// qubits are consumed at the end of a shot (`spec/core.md` §6).
    pub fn measure_value(&mut self, value: Value) -> Result<Value> {
        Ok(match value {
            Value::Qubit(q) => self.measurement(q)?,
            Value::Aggregate(items) => Value::Aggregate(
                items
                    .into_iter()
                    .map(|v| self.measure_value(v))
                    .collect::<Result<_>>()?,
            ),
            other => other,
        })
    }

    /// Samples the current state `shots` times, returning how often each outcome of `qubits`
    /// occurred, with `qubits[k]` at bit `k`. Leaves the state unchanged. `None` if the
    /// backend cannot (only simulators can).
    pub fn sample(&mut self, qubits: &[usize], shots: usize) -> Option<Vec<(u64, usize)>> {
        self.rt.sample_state(qubits, shots)
    }

    /// Calls `func` with `args` and returns its result.
    pub fn call(&mut self, func: FuncId, args: Vec<Value>) -> Result<Value> {
        let program = self.program;
        let function = &program.functions[func.index()];
        match function.extern_kind {
            ExternKind::Host => return self.call_host(func, function, args),
            ExternKind::CImport => {
                return Err(RuntimeError::new(format!(
                    "`extern \"C\"` import `{}` requires native compilation (`noev build`)",
                    function.name
                )));
            }
            ExternKind::None | ExternKind::CExport => {}
        }
        let mut locals: Vec<Value> = function.locals.iter().map(|l| self.default(l.ty)).collect();
        for (i, arg) in args.into_iter().enumerate() {
            locals[i + 1] = arg;
        }
        self.frames.push(locals);
        let control_depth = unsafe { cabi::noev_rt_ctrl_depth(&self.rt) };
        let result = self.run_blocks(function, 0, None);
        // A `return` from inside a `ctrl` block leaves its controls behind.
        unsafe { cabi::noev_rt_ctrl_restore(&mut self.rt, control_depth) };
        let mut frame = self.frames.pop().expect("pushed above");
        result?;
        Ok(std::mem::replace(&mut frame[0], Value::Unit))
    }

    fn call_host(
        &mut self,
        func: FuncId,
        function: &'p Function,
        mut args: Vec<Value>,
    ) -> Result<Value> {
        // A host function only ever sees concrete classical values, never recorded circuit
        // placeholders (`Value::Clbit` / `Value::Cond`).
        if args.iter().any(Value::has_clbits) {
            match &self.rt.mode {
                Mode::Build(Recording {
                    known: Some(bits), ..
                }) => {
                    let bits = *bits;
                    for arg in &mut args {
                        *arg = arg.with_clbits(bits);
                    }
                }
                Mode::Build(Recording { known: None, .. }) => {
                    self.rt.needs_values.set(true);
                    return Err(RuntimeError::unknown(format!(
                        "host function `{}` needs a measurement result",
                        function.name
                    )));
                }
                Mode::Simulate => {}
            }
        }
        let Some(hosts) = self.hosts.clone() else {
            return Err(RuntimeError::new(format!(
                "no host implementation registered for `extern fn {}`",
                function.name
            )));
        };
        let seed = self.rt.next_seed();
        let mut ctx = HostCallContext::new(
            self.program,
            self.backend,
            hosts.clone(),
            seed,
            self.rt.output_clone(),
        );
        hosts.invoke(&function.name, func, &mut ctx, args)
    }

    /// Runs `function`'s blocks from `start` until it returns, or until it reaches `stop`.
    fn run_blocks(
        &mut self,
        function: &'p Function,
        start: usize,
        stop: Option<usize>,
    ) -> Result<()> {
        let mut block = start;
        loop {
            if Some(block) == stop {
                return Ok(());
            }
            let current = &function.blocks[block];
            for (stmt, &span) in current.stmts.iter().zip(&current.spans) {
                self.stmt(stmt).map_err(|e| e.at(span))?;
            }
            block = match &current.term {
                Terminator::Goto(next) => next.index(),
                Terminator::Branch {
                    cond,
                    then,
                    otherwise,
                    control: Some(control),
                } if matches!(self.rt.mode, Mode::Build(_)) => {
                    match self.record_control(function, block, cond, *then, *otherwise, control)? {
                        Some(next) => next.index(),
                        // Not on a measurement result here: an ordinary branch.
                        None if self.truth(cond)? => then.index(),
                        None => otherwise.index(),
                    }
                }
                Terminator::Branch {
                    cond,
                    then,
                    otherwise,
                    ..
                } => {
                    if self.truth(cond)? {
                        then.index()
                    } else {
                        otherwise.index()
                    }
                }
                Terminator::Call {
                    func,
                    args,
                    dest,
                    adjoint,
                    next,
                } => {
                    let args = args
                        .iter()
                        .map(|a| self.operand(a))
                        .collect::<Result<Vec<_>>>()?;
                    let value = if *adjoint {
                        unsafe { cabi::noev_rt_adj_start(&mut self.rt) };
                        let value = self.call(*func, args);
                        let value = match value {
                            Ok(v) => v,
                            Err(err) => {
                                unsafe { cabi::noev_rt_adj_abort(&mut self.rt) };
                                return Err(err);
                            }
                        };
                        if !unsafe { cabi::noev_rt_adj_end(&mut self.rt) } {
                            return Err(self.rt.take_error());
                        }
                        value
                    } else {
                        self.call(*func, args)?
                    };
                    self.store(dest, value)?;
                    next.index()
                }
                Terminator::Undo {
                    func,
                    args,
                    target,
                    next,
                } => {
                    let args = args
                        .iter()
                        .map(|a| self.operand(a))
                        .collect::<Result<Vec<_>>>()?;
                    self.undo(*func, args, target)?;
                    next.index()
                }
                Terminator::Assert {
                    cond,
                    msg,
                    next,
                    span,
                } => {
                    let ok = self.truth(cond)?;
                    if !ok {
                        let text = match msg {
                            Some(op) => match self.operand(op)? {
                                Value::Str(s) => s.to_string(),
                                _ => "assertion failed".to_string(),
                            },
                            None => "assertion failed".to_string(),
                        };
                        let _ = unsafe {
                            cabi::noev_rt_assert(&mut self.rt, false, text.as_ptr(), text.len())
                        };
                        return Err(self.rt.take_error().at(*span));
                    }
                    next.index()
                }
                Terminator::CallIndirect {
                    callee,
                    args,
                    dest,
                    next,
                } => {
                    let callee = self.operand(callee)?;
                    let args = args
                        .iter()
                        .map(|a| self.operand(a))
                        .collect::<Result<Vec<_>>>()?;
                    let value = match callee {
                        Value::FnPtr(idx) => self.call(FuncId(idx), args)?,
                        _ => {
                            return Err(RuntimeError::new(
                                "indirect call target is not a function pointer",
                            ));
                        }
                    };
                    self.store(dest, value)?;
                    next.index()
                }
                Terminator::Return => return Ok(()),
                // A recorded branch that no shot takes: a `match`'s last test failing.
                Terminator::Unreachable
                    if stop.is_some() && matches!(self.rt.mode, Mode::Build(_)) =>
                {
                    return Ok(());
                }
                Terminator::Unreachable => {
                    return Err(RuntimeError::new(format!(
                        "reached unreachable code in `{}`",
                        function.name
                    )));
                }
            };
        }
    }

    /// Records an `if` or `while` on a measurement result as classical control in the circuit
    /// (`Control`), returning where to continue; `None` if its condition does not depend on a
    /// measurement result in this call, so it is an ordinary branch.
    ///
    /// The variables it changes live in classical bits: assigned at the end of each branch,
    /// or before a loop and at the end of each pass. An `if` records both branches, each up
    /// to where they join; a `while` records its body once, up to where it returns to the
    /// condition.
    fn record_control(
        &mut self,
        function: &'p Function,
        head: usize,
        cond: &Operand,
        then: Block,
        otherwise: Block,
        control: &Control,
    ) -> Result<Option<Block>> {
        let carried: Vec<Place> = control.carried.iter().map(|&l| Place::local(l)).collect();
        if !control.repeats {
            let Some(condition) = self.operand(cond)?.condition() else {
                return Ok(None);
            };
            if let Some(known) = self.decided(&condition) {
                return Ok(Some(if known { then } else { otherwise }));
            }
            let before = self.load_all(&carried)?;
            let free = self.recording().free.clone();
            self.recording().decided.push((condition.clone(), true));
            let then_result = self.record_branch(function, then, control.join, &carried);
            self.recording().decided.pop();
            let (mut then_steps, then_values) = then_result?;
            let then_free = std::mem::replace(&mut self.recording().free, free);
            for (place, value) in carried.iter().zip(&before) {
                self.store(place, value.clone())?;
            }
            self.recording().decided.push((condition.clone(), false));
            let else_result = self.record_branch(function, otherwise, control.join, &carried);
            self.recording().decided.pop();
            let (mut else_steps, else_values) = else_result?;
            // A qubit either branch freed is free, and may need a reset.
            let recording = self.recording();
            for (qubit, dirty) in then_free {
                match recording.free.iter_mut().find(|(q, _)| *q == qubit) {
                    Some(entry) => entry.1 |= dirty,
                    None => recording.free.push((qubit, dirty)),
                }
            }
            for (i, place) in carried.iter().enumerate() {
                if then_values[i] == before[i] && else_values[i] == before[i] {
                    continue;
                }
                let (bit, clbit) = self.new_clbit(&before[i]);
                then_steps.push(assign(clbit, &then_values[i])?);
                else_steps.push(assign(clbit, &else_values[i])?);
                self.store(place, bit)?;
            }
            self.recording().circuit.instructions.push(Instruction::If {
                condition,
                then: then_steps,
                otherwise: else_steps,
            });
            return Ok(Some(control.join));
        }

        // A loop: each variable it changes moves into a classical bit first.
        let mut bits = Vec::with_capacity(carried.len());
        for place in &carried {
            let value = self.load(place)?;
            let (bit, clbit) = self.new_clbit(&value);
            let step = assign(clbit, &value)?;
            self.recording().circuit.instructions.push(step);
            self.store(place, bit.clone())?;
            bits.push((bit, clbit));
        }
        // The condition again, now in terms of those bits.
        let block = &function.blocks[head];
        for (stmt, &span) in block.stmts.iter().zip(&block.spans) {
            self.stmt(stmt).map_err(|e| e.at(span))?;
        }
        let Some(condition) = self.operand(cond)?.condition() else {
            return Ok(None);
        };
        let free = self.recording().free.clone();
        // Each pass decides its own conditions.
        let decided = std::mem::take(&mut self.recording().decided);
        self.recording().loops += 1;
        let result = self.record_branch(function, then, control.join, &carried);
        self.recording().loops -= 1;
        self.recording().decided = decided;
        let (mut body, values) = result?;
        for ((place, (bit, clbit)), value) in carried.iter().zip(&bits).zip(&values) {
            body.push(assign(*clbit, value)?);
            self.store(place, bit.clone())?;
        }
        // The loop may run no passes, so what was free still is; everything it freed may need
        // a reset.
        let recording = self.recording();
        for (qubit, _) in free {
            if !recording.free.iter().any(|(q, _)| *q == qubit) {
                recording.free.push((qubit, true));
            }
        }
        for entry in &mut recording.free {
            entry.1 = true;
        }
        recording
            .circuit
            .instructions
            .push(Instruction::While { condition, body });
        // The condition's temporaries were computed for the bits, which is what the code after
        // the loop sees too.
        Ok(Some(otherwise))
    }

    /// How an enclosing recorded branch decided `condition` (or its negation), if one did.
    fn decided(&mut self, condition: &Condition) -> Option<bool> {
        self.recording()
            .decided
            .iter()
            .rev()
            .find_map(|(c, value)| {
                if c == condition {
                    Some(*value)
                } else if Condition::negate(c.clone()) == *condition {
                    Some(!*value)
                } else {
                    None
                }
            })
    }

    /// Records the blocks from `start` up to `stop` into their own list of steps, returning
    /// them and the values of the carried variables at the end.
    fn record_branch(
        &mut self,
        function: &'p Function,
        start: Block,
        stop: Block,
        carried: &[Place],
    ) -> Result<(Vec<Instruction>, Vec<Value>)> {
        let outer = std::mem::take(&mut self.recording().circuit.instructions);
        let result = self.run_blocks(function, start.index(), Some(stop.index()));
        let inner = std::mem::replace(&mut self.recording().circuit.instructions, outer);
        result?;
        Ok((inner, self.load_all(carried)?))
    }

    fn load_all(&self, places: &[Place]) -> Result<Vec<Value>> {
        places.iter().map(|p| self.load(p)).collect()
    }

    /// A new classical bit for a variable whose current value is `like`: the value standing
    /// for the bit, and its index.
    fn new_clbit(&mut self, like: &Value) -> (Value, usize) {
        let circuit = &mut self.recording().circuit;
        let clbit = circuit.clbits;
        circuit.clbits += 1;
        let is_bit = !matches!(like, Value::Bool(_) | Value::Cond(_, false));
        let value = if is_bit {
            Value::Clbit(clbit)
        } else {
            Value::Cond(Rc::new(Condition::Clbit(clbit)), false)
        };
        (value, clbit)
    }

    fn recording(&mut self) -> &mut Recording {
        match &mut self.rt.mode {
            Mode::Build(recording) => recording,
            Mode::Simulate => unreachable!("only while recording"),
        }
    }

    /// The value a local starts with: aggregates are built out so their parts can be
    /// assigned one at a time.
    fn default(&self, ty: Ty) -> Value {
        let types = &self.program.types;
        match types.kind(ty) {
            TyKind::Tuple(elems) => {
                Value::Aggregate(elems.iter().map(|&t| self.default(t)).collect())
            }
            &TyKind::Array(elem, len) => {
                Value::Aggregate((0..len).map(|_| self.default(elem)).collect())
            }
            &TyKind::Struct(s) if types.structs[s.index()].variants.is_some() => {
                Value::Variant(0, Vec::new())
            }
            &TyKind::Struct(s) => Value::Aggregate(
                types.structs[s.index()]
                    .fields
                    .iter()
                    .map(|&(_, t)| self.default(t))
                    .collect(),
            ),
            _ => Value::Unit,
        }
    }
}

// Places and values.

impl Machine<'_> {
    fn resolve(&self, place: &Place) -> Result<Pointer> {
        let mut ptr = Pointer {
            frame: self.frames.len() - 1,
            local: place.local.index(),
            path: Vec::new(),
        };
        for proj in &place.proj {
            match proj {
                Proj::Deref => match self.get(&ptr)? {
                    Value::Ref(target) => ptr = target.clone(),
                    other => {
                        return Err(RuntimeError::new(format!(
                            "expected a reference, found {other:?}"
                        )));
                    }
                },
                Proj::Field(i) => ptr.path.push(*i as usize),
                Proj::Index(index) => {
                    let index = match self.value(index)? {
                        Value::Int(v) => v,
                        other => {
                            return Err(RuntimeError::new(format!(
                                "expected an Int, found {other:?}"
                            )));
                        }
                    };
                    let len = match self.get(&ptr)? {
                        Value::Aggregate(items) => items.len(),
                        other => {
                            return Err(RuntimeError::new(format!(
                                "expected an array, found {other:?}"
                            )));
                        }
                    };
                    let Some(index) = index.to_i64().filter(|&i| i >= 0 && (i as usize) < len)
                    else {
                        return Err(RuntimeError::new(format!(
                            "index {index} is out of range for an array of length {len}"
                        )));
                    };
                    ptr.path.push(index as usize);
                }
            }
        }
        Ok(ptr)
    }

    fn get(&self, ptr: &Pointer) -> Result<&Value> {
        let mut value = &self.frames[ptr.frame][ptr.local];
        for &step in &ptr.path {
            value = match value {
                Value::Aggregate(items) | Value::Variant(_, items) => items
                    .get(step)
                    .ok_or_else(|| RuntimeError::new("this variant does not hold that value"))?,
                other => return Err(RuntimeError::new(format!("cannot take part of {other:?}"))),
            };
        }
        Ok(value)
    }

    fn get_mut(&mut self, ptr: &Pointer) -> Result<&mut Value> {
        let mut value = &mut self.frames[ptr.frame][ptr.local];
        for &step in &ptr.path {
            value = match value {
                Value::Aggregate(items) | Value::Variant(_, items) => items
                    .get_mut(step)
                    .ok_or_else(|| RuntimeError::new("this variant does not hold that value"))?,
                other => return Err(RuntimeError::new(format!("cannot take part of {other:?}"))),
            };
        }
        Ok(value)
    }

    fn load(&self, place: &Place) -> Result<Value> {
        let ptr = self.resolve(place)?;
        self.get(&ptr).cloned()
    }

    fn store(&mut self, place: &Place, value: Value) -> Result<()> {
        let ptr = self.resolve(place)?;
        *self.get_mut(&ptr)? = value;
        Ok(())
    }

    fn operand(&self, op: &Operand) -> Result<Value> {
        match op {
            Operand::Copy(place) | Operand::Move(place) => self.load(place),
            Operand::Const(c) => Ok(match *c {
                Const::Unit => Value::Unit,
                Const::Int(v) => Value::Int(Int::from(v)),
                Const::Sized(v, w) => Value::Sized(v, w),
                Const::F32(v) => Value::F32(v),
                Const::Complex(re, im) => Value::Complex(re, im),
                Const::C32(re, im) => Value::C32(re, im),
                Const::Float(v) => Value::Float(v),
                Const::Bool(v) => Value::Bool(v),
                Const::Bit(v) => Value::Bit(v),
            }),
        }
    }

    /// An operand's value where an operation needs it: a recorded measurement result becomes
    /// a concrete placeholder, noting that outcomes will need replaying.
    fn value(&self, op: &Operand) -> Result<Value> {
        let value = self.operand(op)?;
        Ok(self.concrete(value))
    }

    fn concrete(&self, value: Value) -> Value {
        if let Mode::Build(Recording {
            known: Some(bits), ..
        }) = self.rt.mode
        {
            return value.with_clbits(bits);
        }
        match value {
            Value::Clbit(_) | Value::Cond(_, true) => {
                self.rt.needs_values.set(true);
                Value::Bit(false)
            }
            Value::Cond(_, false) => {
                self.rt.needs_values.set(true);
                Value::Bool(false)
            }
            Value::Aggregate(items) if items.iter().any(Value::has_clbits) => {
                Value::Aggregate(items.into_iter().map(|v| self.concrete(v)).collect())
            }
            other => other,
        }
    }

    /// An `Int` where a machine-sized one is needed (an index, a count).
    fn int(&self, op: &Operand) -> Result<i64> {
        match self.value(op)? {
            Value::Int(v) => v
                .to_i64()
                .ok_or_else(|| RuntimeError::new(format!("{v} is too large here"))),
            other => Err(RuntimeError::new(format!(
                "expected an Int, found {other:?}"
            ))),
        }
    }

    fn float(&self, op: &Operand) -> Result<f64> {
        match self.value(op)? {
            Value::Float(v) => Ok(v),
            other => Err(RuntimeError::new(format!(
                "expected a Float, found {other:?}"
            ))),
        }
    }

    fn truth(&self, op: &Operand) -> Result<bool> {
        match self.value(op)? {
            Value::Bool(v) | Value::Bit(v) => Ok(v),
            other => Err(RuntimeError::new(format!(
                "expected a Bool or Bit, found {other:?}"
            ))),
        }
    }

    fn qubit(&self, place: &Place) -> Result<usize> {
        match self.load(place)? {
            Value::Qubit(q) => Ok(q),
            other => Err(RuntimeError::new(format!(
                "expected a qubit, found {other:?}"
            ))),
        }
    }
}

// Statements.

impl Machine<'_> {
    fn stmt(&mut self, stmt: &Stmt) -> Result<()> {
        match stmt {
            Stmt::Assign(place, value) => {
                let value = match value {
                    Rvalue::Amplitudes(register) => self.amplitudes(register)?,
                    value => self.rvalue(value)?,
                };
                self.store(place, value)
            }
            Stmt::Prepare { qubit, label } => {
                let qubit = self.qubit(qubit)?;
                let label = self.operand(label)?;
                self.prepare_label(qubit, &label)
            }
            Stmt::IntoZ { qubit, label } => {
                let qubit = self.qubit(qubit)?;
                if let Value::Variant(index, _) = self.operand(label)? {
                    let label = state_label(index)?;
                    for &(gate, adjoint) in noev_ir::ir::into_z(label) {
                        self.apply_gate(gate, adjoint, &[], &[qubit])?;
                    }
                }
                Ok(())
            }
            Stmt::Alloc(place) => {
                let qubit = self.allocate()?;
                self.store(place, Value::Qubit(qubit))
            }
            Stmt::Gate {
                gate,
                adjoint,
                qubits,
                params,
            } => {
                // A two-qubit matrix acts on a `[Qubit; 2]`: its qubits, in order.
                let targets = if *gate == Gate::Unitary {
                    let mut targets = Vec::new();
                    for q in qubits {
                        self.load(q)?.qubits(&mut targets);
                    }
                    targets
                } else {
                    qubits
                        .iter()
                        .map(|q| self.qubit(q))
                        .collect::<Result<Vec<_>>>()?
                };
                let params = if *gate == Gate::Unitary {
                    let matrix = self.value(&params[0])?;
                    crate::unitary::params(&matrix).map_err(RuntimeError::new)?
                } else {
                    params
                        .iter()
                        .map(|p| self.float(p))
                        .collect::<Result<Vec<_>>>()?
                };
                self.apply_gate(*gate, *adjoint, &params, &targets)
            }
            Stmt::Measure { dest, qubit } => {
                let qubit = self.qubit(qubit)?;
                let value = self.measurement(qubit)?;
                self.store(dest, value)
            }
            Stmt::MeasureReset { dest, qubit } => {
                let qubit = self.qubit(qubit)?;
                let value = self.measurement_reset(qubit)?;
                self.store(dest, value)
            }
            Stmt::Reset(place) => {
                let qubit = self.qubit(place)?;
                if unsafe { cabi::noev_rt_qubit_reset(&mut self.rt, NoevQubit(qubit)) } {
                    Ok(())
                } else {
                    Err(self.rt.take_error())
                }
            }
            Stmt::Release(place) => {
                let qubit = self.qubit(place)?;
                self.release_qubit(qubit)
            }
            Stmt::CtrlPush { controls, negated } => {
                let mut qubits = Vec::new();
                for place in controls {
                    self.load(place)?.qubits(&mut qubits);
                }
                let handles: Vec<NoevQubit> = qubits.into_iter().map(NoevQubit).collect();
                if negated.is_empty() {
                    unsafe {
                        cabi::noev_rt_ctrl_push(&mut self.rt, handles.as_ptr(), handles.len())
                    };
                    Ok(())
                } else {
                    let mut neg_qubits = Vec::new();
                    for place in negated {
                        self.load(place)?.qubits(&mut neg_qubits);
                    }
                    let neg_handles: Vec<NoevQubit> =
                        neg_qubits.into_iter().map(NoevQubit).collect();
                    if unsafe {
                        cabi::noev_rt_ctrl_push_neg(
                            &mut self.rt,
                            handles.as_ptr(),
                            handles.len(),
                            neg_handles.as_ptr(),
                            neg_handles.len(),
                        )
                    } {
                        Ok(())
                    } else {
                        Err(self.rt.take_error())
                    }
                }
            }
            Stmt::CtrlPop => {
                unsafe { cabi::noev_rt_ctrl_pop(&mut self.rt) };
                Ok(())
            }
            Stmt::WithStart => {
                unsafe { cabi::noev_rt_with_start(&mut self.rt) };
                Ok(())
            }
            Stmt::WithDo => {
                unsafe { cabi::noev_rt_with_do(&mut self.rt) };
                Ok(())
            }
            Stmt::WithEnd => {
                if unsafe { cabi::noev_rt_with_end(&mut self.rt) } {
                    Ok(())
                } else {
                    Err(self.rt.take_error())
                }
            }
            Stmt::AdjStart => {
                unsafe { cabi::noev_rt_adj_start(&mut self.rt) };
                Ok(())
            }
            Stmt::AdjEnd => {
                if unsafe { cabi::noev_rt_adj_end(&mut self.rt) } {
                    Ok(())
                } else {
                    Err(self.rt.take_error())
                }
            }
            Stmt::Sample {
                dest,
                func,
                args,
                shots,
                elem,
            } => {
                let dist = self.repeated_run(|m| {
                    let args = args
                        .iter()
                        .map(|a| m.value(a))
                        .collect::<Result<Vec<_>>>()?;
                    let shots = usize::try_from(m.int(shots)?).map_err(|_| {
                        RuntimeError::new("`sample` needs a positive number of shots")
                    })?;
                    let seed = unsafe { cabi::noev_rt_next_seed(&mut m.rt) };
                    let program = m.program;
                    let elem = *elem;
                    let dist = crate::sampling::sample_with_hosts(
                        program,
                        m.backend,
                        m.hosts.as_ref(),
                        *func,
                        args,
                        shots,
                        seed,
                        |v| format::display(program, v, elem),
                    )?;
                    Ok(Value::Distribution(Rc::new(dist)))
                })?;
                self.store(dest, dist)
            }
            Stmt::Print { stderr, args } => {
                let mut line = String::new();
                for (i, (op, ty)) in args.iter().enumerate() {
                    if i > 0 {
                        line.push(' ');
                    }
                    line.push_str(&format::display(self.program, &self.value(op)?, *ty));
                }
                line.push('\n');
                let bytes = line.as_bytes();
                if unsafe {
                    cabi::noev_rt_write(&mut self.rt, *stderr, bytes.as_ptr(), bytes.len())
                } {
                    Ok(())
                } else {
                    Err(self.rt.take_error())
                }
            }
            Stmt::Qasm { parts, qubits } => {
                let mut qubit_handles = Vec::with_capacity(qubits.len());
                for place in qubits {
                    qubit_handles.push(cabi::NoevQubit(self.qubit(place)?));
                }
                let mut template = String::new();
                for part in parts {
                    match part {
                        QasmPart::Text(text) => template.push_str(text),
                        QasmPart::Qubit(idx) => {
                            use std::fmt::Write as _;
                            let _ = write!(template, "\x01{idx}\x01");
                        }
                        QasmPart::Value(op, ty) => {
                            template.push_str(&format::display(
                                self.program,
                                &self.value(op)?,
                                *ty,
                            ));
                        }
                    }
                }
                let bytes = template.as_bytes();
                if unsafe {
                    cabi::noev_qis_qasm(
                        &mut self.rt,
                        bytes.as_ptr(),
                        bytes.len(),
                        qubit_handles.as_ptr(),
                        qubit_handles.len(),
                    )
                } {
                    Ok(())
                } else {
                    Err(self.rt.take_error())
                }
            }
            Stmt::StdCall { op, args, dest } => {
                let mut arg_vals = Vec::with_capacity(args.len());
                for (arg_op, _) in args {
                    let mut val = self.value(arg_op)?;
                    while let Value::Ref(ptr) = val {
                        val = self.get(&ptr)?.clone();
                    }
                    arg_vals.push(val);
                }
                let result = crate::std_ops::eval(&mut self.rt, *op, arg_vals)?;
                if let Some((place, _)) = dest {
                    self.store(place, result)?;
                }
                Ok(())
            }
            Stmt::Overlap {
                dest,
                bra,
                ket,
                observable,
                precision,
            } => {
                let observable = match observable {
                    Some(o) => match self.operand(o)? {
                        Value::Observable(observable) => Some(observable),
                        _ => return Err(RuntimeError::new("expected an observable")),
                    },
                    None => None,
                };
                let precision = self.precision(precision.as_ref())?;
                let bra_args = self.prep_args(bra)?;
                let ket_args = self.prep_args(ket)?;
                let value = self.repeated_run(|m| {
                    let seed = unsafe { cabi::noev_rt_next_seed(&mut m.rt) };
                    let sides = Sides {
                        bra,
                        bra_args,
                        ket,
                        ket_args,
                    };
                    let (re, im) = overlap(
                        m.program,
                        m.backend,
                        m.hosts.as_ref(),
                        &sides,
                        observable.as_ref(),
                        precision,
                        seed,
                    )?;
                    Ok(Value::Complex(re, im))
                })?;
                self.store(dest, value)
            }
            Stmt::Expectation {
                dest,
                prep,
                observable,
                precision,
            } => {
                let Value::Observable(observable) = self.operand(observable)? else {
                    return Err(RuntimeError::new("expected an observable"));
                };
                let precision = match precision {
                    Some(p) => self.float(p)?,
                    None => DEFAULT_PRECISION,
                };
                if !(precision > 0.0 && precision.is_finite()) {
                    return Err(RuntimeError::new(format!(
                        "an expectation value's precision must be positive, not {precision}"
                    )));
                }
                let prep_args = match prep {
                    Prep::Ket(_) => Vec::new(),
                    Prep::Call(_, args) => args
                        .iter()
                        .map(|a| self.operand(a))
                        .collect::<Result<Vec<_>>>()?,
                };
                let value = self.repeated_run(|m| {
                    let seed = unsafe { cabi::noev_rt_next_seed(&mut m.rt) };
                    let value = expectation(
                        m.program,
                        m.backend,
                        m.hosts.as_ref(),
                        prep,
                        prep_args,
                        &observable,
                        precision,
                        seed,
                    )?;
                    Ok(Value::Float(value))
                })?;
                self.store(dest, value)
            }
        }
    }

    /// Applies a Pauli product to `qubits` (indices into them), each gate controlled by
    /// `control` if given.
    fn paulis(
        &mut self,
        product: &[(usize, Pauli)],
        qubits: &[usize],
        control: Option<usize>,
    ) -> Result<()> {
        if let Some(c) = control {
            let h = NoevQubit(c);
            unsafe { cabi::noev_rt_ctrl_push(&mut self.rt, &h, 1) };
        }
        let result = (|| -> Result<()> {
            for &(index, pauli) in product {
                let qubit = *qubits.get(index).ok_or_else(|| {
                    RuntimeError::new(format!("the observable's qubit {index} is not prepared"))
                })?;
                let gate = match pauli {
                    Pauli::X => Gate::X,
                    Pauli::Y => Gate::Y,
                    Pauli::Z => Gate::Z,
                };
                self.apply_gate(gate, false, &[], &[qubit])?;
            }
            Ok(())
        })();
        if control.is_some() {
            unsafe { cabi::noev_rt_ctrl_pop(&mut self.rt) };
        }
        result
    }

    /// A `within` precision, or the default; it must be positive.
    fn precision(&self, precision: Option<&Operand>) -> Result<f64> {
        let precision = match precision {
            Some(p) => self.float(p)?,
            None => DEFAULT_PRECISION,
        };
        if !(precision > 0.0 && precision.is_finite()) {
            return Err(RuntimeError::new(format!(
                "a precision must be positive, not {precision}"
            )));
        }
        Ok(precision)
    }

    /// The classical arguments of a preparation.
    fn prep_args(&self, prep: &Prep) -> Result<Vec<Value>> {
        match prep {
            Prep::Ket(_) => Ok(Vec::new()),
            Prep::Call(_, args) => args.iter().map(|a| self.operand(a)).collect(),
        }
    }

    /// Prepares the fresh `qubit` as a computed label says (`spec/types.md` §3): a `Bit`, which
    /// while recording may be a measurement result, making the `x` conditional; or a `State`.
    fn prepare_label(&mut self, qubit: usize, label: &Value) -> Result<()> {
        let gates = match label {
            Value::Bit(bit) => {
                if *bit {
                    self.apply_gate(Gate::X, false, &[], &[qubit])?;
                }
                return Ok(());
            }
            Value::Variant(index, _) => noev_ir::ir::label_gates(state_label(*index)?),
            other => {
                let Some(condition) = other.condition() else {
                    return Err(RuntimeError::new(format!(
                        "expected a Bit or State label, found {other:?}"
                    )));
                };
                let Mode::Build(recording) = &mut self.rt.mode else {
                    unreachable!("measurement results are only unknown while recording")
                };
                recording.circuit.instructions.push(Instruction::If {
                    condition,
                    then: vec![Instruction::Gate(gate_op(Gate::X, false, qubit))],
                    otherwise: Vec::new(),
                });
                return Ok(());
            }
        };
        for &gate in gates {
            self.apply_gate(gate, false, &[], &[qubit])?;
        }
        Ok(())
    }

    /// `amplitudes(r)`: the register's state, from a simulator running gate by gate.
    fn amplitudes(&mut self, register: &Operand) -> Result<Value> {
        let mut qubits = Vec::new();
        match self.operand(register)? {
            Value::Ref(ptr) => self.get(&ptr)?.qubits(&mut qubits),
            other => other.qubits(&mut qubits),
        }
        let handles: Vec<NoevQubit> = qubits.into_iter().map(NoevQubit).collect();
        let mut buf = vec![NoevComplex::default(); 1usize << handles.len()];
        let ok = unsafe {
            cabi::noev_rt_amplitudes(
                &mut self.rt,
                handles.as_ptr(),
                handles.len(),
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        if !ok {
            return Err(self.rt.take_error());
        }
        Ok(Value::Aggregate(
            buf.into_iter()
                .map(|c| Value::Complex(c.re, c.im))
                .collect(),
        ))
    }

    /// Releases `qubit`, which must be in \|0⟩ (`spec/ownership.md` §9, §11).
    fn release_qubit(&mut self, qubit: usize) -> Result<()> {
        if unsafe { cabi::noev_rt_qubit_release(&mut self.rt, NoevQubit(qubit)) } {
            Ok(())
        } else {
            Err(self.rt.take_error())
        }
    }

    /// Dispatches a core gate through the QIR-shaped Runtime C ABI (`spec/runtime.md` §4).
    fn apply_gate(
        &mut self,
        gate: Gate,
        adjoint: bool,
        params: &[f64],
        targets: &[usize],
    ) -> Result<()> {
        let rt: *mut NoevRuntime = &mut self.rt;
        let ok = match gate {
            Gate::Unitary => {
                let qs: Vec<NoevQubit> = targets.iter().map(|&q| NoevQubit(q)).collect();
                unsafe {
                    cabi::noev_qis_unitary(
                        rt,
                        qs.as_ptr(),
                        qs.len(),
                        params.as_ptr(),
                        params.len(),
                        adjoint,
                    )
                }
            }
            Gate::Swap => {
                if targets.len() != 2 {
                    return Err(RuntimeError::new("a gate with the wrong number of qubits"));
                }
                unsafe { cabi::noev_qis_swap(rt, NoevQubit(targets[0]), NoevQubit(targets[1])) }
            }
            _ => {
                if targets.len() != 1 {
                    return Err(RuntimeError::new("a gate with the wrong number of qubits"));
                }
                let q = NoevQubit(targets[0]);
                unsafe {
                    match gate {
                        Gate::X => cabi::noev_qis_x(rt, q),
                        Gate::Y => cabi::noev_qis_y(rt, q),
                        Gate::Z => cabi::noev_qis_z(rt, q),
                        Gate::H => cabi::noev_qis_h(rt, q),
                        Gate::S if adjoint => cabi::noev_qis_s_adj(rt, q),
                        Gate::S => cabi::noev_qis_s(rt, q),
                        Gate::T if adjoint => cabi::noev_qis_t_adj(rt, q),
                        Gate::T => cabi::noev_qis_t(rt, q),
                        Gate::Rx => {
                            let theta = if adjoint { -params[0] } else { params[0] };
                            cabi::noev_qis_rx(rt, theta, q)
                        }
                        Gate::Ry => {
                            let theta = if adjoint { -params[0] } else { params[0] };
                            cabi::noev_qis_ry(rt, theta, q)
                        }
                        Gate::Rz => {
                            let theta = if adjoint { -params[0] } else { params[0] };
                            cabi::noev_qis_rz(rt, theta, q)
                        }
                        Gate::P => {
                            let theta = if adjoint { -params[0] } else { params[0] };
                            cabi::noev_qis_p(rt, theta, q)
                        }
                        Gate::U if adjoint => {
                            cabi::noev_qis_u_adj(rt, params[0], params[1], params[2], q)
                        }
                        Gate::U => cabi::noev_qis_u(rt, params[0], params[1], params[2], q),
                        Gate::Swap | Gate::Unitary => unreachable!(),
                    }
                }
            }
        };
        if ok {
            Ok(())
        } else {
            Err(self.rt.take_error())
        }
    }

    /// `<ψ| x` with a preparation `ψ = func(args)`: undoes it on `target`'s qubits
    /// (`spec/ownership.md` §12).
    fn undo(&mut self, func: FuncId, args: Vec<Value>, target: &Place) -> Result<()> {
        let mut given = Vec::new();
        self.load(target)?.qubits(&mut given);
        self.unprepare(&Prep::Call(func, Vec::new()), args, &given, None)
    }

    /// The gates a preparation would apply to the qubits it creates, without applying them;
    /// the qubits, still \|0⟩, are freed. Returns the qubits it made, in order, and the gates.
    fn record_prep(&mut self, prep: &Prep, args: Vec<Value>) -> Result<(Vec<usize>, Vec<Op>)> {
        self.rt.record_ops_start();
        let made = self.prepare(prep, args);
        let (ops, _) = self.rt.record_ops_end();
        let made = made?;
        for &qubit in &made {
            self.release_qubit(qubit)?;
        }
        Ok((made, ops))
    }

    /// Applies `ops`, recorded on the qubits `from`, to the qubits `onto` instead: in reverse
    /// and inverted when `inverse`, and each also controlled by `control` if given.
    fn replay(
        &mut self,
        ops: Vec<Op>,
        from: &[usize],
        onto: &[usize],
        inverse: bool,
        control: Option<usize>,
    ) -> Result<()> {
        self.rt.replay_ops(ops, from, onto, inverse, control)
    }

    /// Undoes `prep` on the qubits `onto`, controlled by `control` if given.
    fn unprepare(
        &mut self,
        prep: &Prep,
        args: Vec<Value>,
        onto: &[usize],
        control: Option<usize>,
    ) -> Result<()> {
        let (made, ops) = self.record_prep(prep, args)?;
        self.replay(ops, &made, onto, true, control)
    }

    /// A qubit in \|0⟩: allocated through the Runtime C ABI.
    fn allocate(&mut self) -> Result<usize> {
        let mut q = NoevQubit(0);
        if unsafe { cabi::noev_rt_qubit_allocate(&mut self.rt, &mut q) } {
            Ok(q.0)
        } else {
            Err(self.rt.take_error())
        }
    }

    /// Measures a qubit through the Runtime C ABI: its `Bit`, or while recording, the
    /// classical bit it was measured into.
    fn measurement(&mut self, qubit: usize) -> Result<Value> {
        let mut res = NoevResult(0);
        if !unsafe { cabi::noev_qis_mz(&mut self.rt, NoevQubit(qubit), &mut res) } {
            return Err(self.rt.take_error());
        }
        if cabi::noev_rt_result_is_clbit(res) {
            Ok(Value::Clbit(cabi::noev_rt_result_clbit_index(res)))
        } else {
            Ok(Value::Bit(res.as_bit()))
        }
    }

    fn measurement_reset(&mut self, qubit: usize) -> Result<Value> {
        let mut res = NoevResult(0);
        if !unsafe { cabi::noev_qis_mz_reset(&mut self.rt, NoevQubit(qubit), &mut res) } {
            return Err(self.rt.take_error());
        }
        if cabi::noev_rt_result_is_clbit(res) {
            Ok(Value::Clbit(cabi::noev_rt_result_clbit_index(res)))
        } else {
            Ok(Value::Bit(res.as_bit()))
        }
    }
}

/// A one-qubit gate on `qubit`, with no parameters or controls.
fn gate_op(gate: Gate, adjoint: bool, qubit: usize) -> Op {
    Op {
        gate,
        adjoint,
        params: Vec::new(),
        controls: Vec::new(),
        targets: vec![qubit],
    }
}

/// The label of the standard library's `State` variant number `index`.
fn state_label(index: u32) -> Result<noev_syntax::state::Label> {
    noev_syntax::state::Label::from_index(index)
        .ok_or_else(|| RuntimeError::new(format!("no State variant {index}")))
}

/// The step that sets classical bit `clbit` to a `Bit` or `Bool` value, known or not.
fn assign(clbit: usize, value: &Value) -> Result<Instruction> {
    let (value, _) = value.logic().ok_or_else(|| {
        RuntimeError::new(format!(
            "expected a Bit or Bool to keep in a circuit, found {value:?}"
        ))
    })?;
    Ok(Instruction::Assign { clbit, value })
}

fn backend_error(error: BackendError) -> RuntimeError {
    RuntimeError::new(error.0)
}

// Expressions.

impl Machine<'_> {
    fn rvalue(&self, value: &Rvalue) -> Result<Value> {
        Ok(match value {
            Rvalue::Use(op) => self.operand(op)?,
            Rvalue::Unary(UnOp::Not | UnOp::BitNot, x)
                if let Some(v) = self.operand(x)?.symbolic_logic(None, None) =>
            {
                v
            }
            Rvalue::Unary(op, x) => unary(*op, self.value(x)?)?,
            Rvalue::Binary(op, a, b)
                if let Some(v) = self
                    .operand(a)?
                    .symbolic_logic(Some(*op), Some(&self.operand(b)?)) =>
            {
                v
            }
            Rvalue::Binary(op, a, b) => binary(*op, self.value(a)?, self.value(b)?)?,
            Rvalue::Aggregate(ops) => {
                Value::Aggregate(ops.iter().map(|o| self.operand(o)).collect::<Result<_>>()?)
            }
            Rvalue::Repeat(op, n) => Value::Aggregate(vec![self.operand(op)?; *n as usize]),
            Rvalue::Ref { place, .. } => Value::Ref(self.resolve(place)?),
            // `Bool(b)` and `Bit(flag)` keep a recorded result symbolic.
            Rvalue::Convert(target @ (Ty::BOOL | Ty::BIT), op)
                if let Some(condition) = self.operand(op)?.condition() =>
            {
                Value::Cond(Rc::new(condition), *target == Ty::BIT)
            }
            Rvalue::Convert(target, op) => convert(*target, self.value(op)?)?,
            Rvalue::TryConvert(target, op) => {
                let width = target.width().expect("checked: a sized integer");
                sized::try_from(&self.value(op)?, width)?
            }
            Rvalue::Math(math, ops) => {
                let args = ops
                    .iter()
                    .map(|o| self.operand(o))
                    .collect::<Result<Vec<_>>>()?;
                maths(*math, &args)?
            }
            Rvalue::Amplitudes(_) => unreachable!("read by its statement, which needs the session"),
            Rvalue::LabelBit(op) => match self.operand(op)? {
                Value::Variant(index, _) => Value::Bit(state_label(index)?.outcome()),
                bit => bit,
            },
            Rvalue::BigInt(text) => Value::Int(
                Int::parse(text)
                    .ok_or_else(|| RuntimeError::new(format!("`{text}` is not an Int")))?,
            ),
            Rvalue::FloatConst(c) => Value::Float(match c {
                FloatConst::Pi => std::f64::consts::PI,
                FloatConst::Tau => std::f64::consts::TAU,
                FloatConst::E => std::f64::consts::E,
            }),
            Rvalue::Pauli(p, index) => {
                let index = self.qubit_index(index)?;
                let pauli = match p {
                    IrPauli::X => Pauli::X,
                    IrPauli::Y => Pauli::Y,
                    IrPauli::Z => Pauli::Z,
                };
                Value::Observable(Observable::pauli(pauli, index))
            }
            Rvalue::Identity => Value::Observable(Observable::identity()),
            Rvalue::Variant(index, ops) => Value::Variant(
                *index,
                ops.iter().map(|o| self.operand(o)).collect::<Result<_>>()?,
            ),
            Rvalue::Tag(op) => match self.value(op)? {
                Value::Variant(index, _) => Value::Int(Int::from(i64::from(index))),
                other => {
                    return Err(RuntimeError::new(format!(
                        "expected an enum value, found {other:?}"
                    )));
                }
            },
            Rvalue::Dist(method, ops, elem) => {
                let Value::Distribution(dist) = self.operand(&ops[0])? else {
                    return Err(RuntimeError::new("expected a distribution"));
                };
                if dist.not_run && *method != DistMethod::Shots {
                    return Err(RuntimeError::unknown(
                        "the program uses the results of a `sample`",
                    ));
                }
                let key = |m: &Self, i: usize| -> Result<String> {
                    Ok(format::display(m.program, &m.value(&ops[i])?, *elem))
                };
                match method {
                    DistMethod::Shots => Value::Int(Int::from(dist.shots as i64)),
                    DistMethod::Count => Value::Int(Int::from(dist.count(&key(self, 1)?) as i64)),
                    DistMethod::Probability => {
                        Value::Float(dist.count(&key(self, 1)?) as f64 / dist.shots as f64)
                    }
                    DistMethod::MostLikely => dist.outcomes[0].value.clone(),
                    DistMethod::Len => Value::Int(Int::from(dist.outcomes.len() as i64)),
                    DistMethod::Outcomes => {
                        let pairs: Vec<Value> = dist
                            .outcomes
                            .iter()
                            .map(|o| {
                                Value::Aggregate(vec![
                                    o.value.clone(),
                                    Value::Int(Int::from(o.count as i64)),
                                ])
                            })
                            .collect();
                        Value::Vec(std::rc::Rc::new(std::cell::RefCell::new(pairs)))
                    }
                    DistMethod::Combine => {
                        let Value::Distribution(other) = self.operand(&ops[1])? else {
                            return Err(RuntimeError::new("expected a distribution"));
                        };
                        if other.not_run {
                            return Err(RuntimeError::unknown(
                                "the program uses the results of a `sample`",
                            ));
                        }
                        let mut merged = dist.outcomes.clone();
                        for o in &other.outcomes {
                            if let Some(existing) = merged.iter_mut().find(|e| e.key == o.key) {
                                existing.count += o.count;
                            } else {
                                merged.push(o.clone());
                            }
                        }
                        merged
                            .sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.key.cmp(&b.key)));
                        Value::Distribution(std::rc::Rc::new(crate::value::Distribution {
                            shots: dist.shots + other.shots,
                            outcomes: merged,
                            not_run: false,
                            from_circuit: dist.from_circuit && other.from_circuit,
                        }))
                    }
                }
            }
            Rvalue::Format(parts) => {
                let mut text = String::new();
                for part in parts {
                    match part {
                        FormatPart::Text(t) => text.push_str(t),
                        FormatPart::Value(op, ty, spec) => {
                            text.push_str(&format::format(
                                self.program,
                                &self.value(op)?,
                                *ty,
                                spec.as_ref(),
                            ));
                        }
                    }
                }
                Value::Str(text.into())
            }
            Rvalue::Projector {
                x_basis,
                index,
                bit,
            } => {
                let index = self.qubit_index(index)?;
                let bit = self.truth(bit)?;
                Value::Observable(Observable::projector(*x_basis, index, bit))
            }
            Rvalue::FnPtr(func) => Value::FnPtr(func.0),
        })
    }

    fn qubit_index(&self, op: &Operand) -> Result<usize> {
        let index = self.int(op)?;
        usize::try_from(index)
            .map_err(|_| RuntimeError::new(format!("qubit index {index} is negative")))
    }
}

fn unary(op: UnOp, x: Value) -> Result<Value> {
    Ok(match (op, x) {
        (UnOp::Neg, Value::Int(v)) => Value::Int(v.neg()),
        (UnOp::Neg, Value::Float(v)) => Value::Float(-v),
        (UnOp::Neg, Value::F32(v)) => Value::F32(-v),
        (UnOp::Neg, Value::Complex(re, im)) => Value::Complex(-re, -im),
        (UnOp::Neg, Value::C32(re, im)) => Value::C32(-re, -im),
        (UnOp::Neg, Value::Sized(v, w)) => sized::neg(v, w)?,
        (UnOp::BitNot, Value::Sized(v, w)) => sized::not(v, w),
        (UnOp::Neg, Value::Observable(o)) => Value::Observable(o.scale(-1.0)),
        (UnOp::BitNot, Value::Int(v)) => Value::Int(v.not()),
        (UnOp::BitNot, Value::Bit(v)) => Value::Bit(!v),
        (UnOp::Not, Value::Bool(v)) => Value::Bool(!v),
        (op, x) => return Err(RuntimeError::new(format!("cannot apply {op:?} to {x:?}"))),
    })
}

fn binary(op: BinOp, a: Value, b: Value) -> Result<Value> {
    use BinOp::*;
    Ok(match (a, b) {
        (Value::Int(a), Value::Int(b)) => match op {
            Add => Value::Int(a.add(&b)),
            Sub => Value::Int(a.sub(&b)),
            Mul => Value::Int(a.mul(&b)),
            Div => Value::Int(
                a.div(&b)
                    .ok_or_else(|| RuntimeError::new("division by zero"))?,
            ),
            Rem => Value::Int(
                a.rem(&b)
                    .ok_or_else(|| RuntimeError::new("remainder by zero"))?,
            ),
            BitAnd => Value::Int(a.and(&b)),
            BitOr => Value::Int(a.or(&b)),
            BitXor => Value::Int(a.xor(&b)),
            Shl | Shr => {
                let shift = b
                    .to_i64()
                    .and_then(|s| u32::try_from(s).ok())
                    .ok_or_else(|| RuntimeError::new(format!("cannot shift by {b}")))?;
                Value::Int(if op == Shl {
                    a.shl(shift)
                } else {
                    a.shr(shift)
                })
            }
            Eq => Value::Bool(a == b),
            NotEq => Value::Bool(a != b),
            Lt => Value::Bool(a < b),
            Le => Value::Bool(a <= b),
            Gt => Value::Bool(a > b),
            Ge => Value::Bool(a >= b),
            And | Or => return Err(RuntimeError::new("logic on Int")),
        },
        (Value::Sized(a, w), b) => sized::binary(op, a, w, &b)?,
        (Value::Complex(ar, ai), Value::Complex(br, bi)) => complex(op, (ar, ai), (br, bi))?,
        (Value::C32(ar, ai), Value::C32(br, bi)) => {
            let wide = (f64::from(ar), f64::from(ai));
            match complex(op, wide, (f64::from(br), f64::from(bi)))? {
                Value::Complex(re, im) => Value::C32(re as f32, im as f32),
                other => other,
            }
        }
        (Value::F32(a), Value::F32(b)) => match op {
            Add => Value::F32(a + b),
            Sub => Value::F32(a - b),
            Mul => Value::F32(a * b),
            Div => Value::F32(a / b),
            Rem => Value::F32(a % b),
            Eq => Value::Bool(a == b),
            NotEq => Value::Bool(a != b),
            Lt => Value::Bool(a < b),
            Le => Value::Bool(a <= b),
            Gt => Value::Bool(a > b),
            Ge => Value::Bool(a >= b),
            _ => return Err(RuntimeError::new(format!("{} on f32", op.as_str()))),
        },
        (Value::Float(a), Value::Float(b)) => match op {
            Add => Value::Float(a + b),
            Sub => Value::Float(a - b),
            Mul => Value::Float(a * b),
            Div => Value::Float(a / b),
            Rem => Value::Float(a % b),
            Eq => Value::Bool(a == b),
            NotEq => Value::Bool(a != b),
            Lt => Value::Bool(a < b),
            Le => Value::Bool(a <= b),
            Gt => Value::Bool(a > b),
            Ge => Value::Bool(a >= b),
            _ => return Err(RuntimeError::new(format!("{} on Float", op.as_str()))),
        },
        (Value::Bool(a), Value::Bool(b)) => match op {
            And => Value::Bool(a && b),
            Or => Value::Bool(a || b),
            Eq => Value::Bool(a == b),
            NotEq => Value::Bool(a != b),
            _ => return Err(RuntimeError::new(format!("{} on Bool", op.as_str()))),
        },
        // Element by element, each by its own type's `==`.
        (Value::Aggregate(xs), Value::Aggregate(ys)) if matches!(op, Eq | NotEq) => {
            let mut same = xs.len() == ys.len();
            for (x, y) in xs.into_iter().zip(ys) {
                if !same {
                    break;
                }
                same = binary(Eq, x, y)? == Value::Bool(true);
            }
            Value::Bool(same == (op == Eq))
        }
        (Value::Vec(a), Value::Vec(b)) if matches!(op, Eq | NotEq) => {
            let xs = a.borrow().clone();
            let ys = b.borrow().clone();
            let mut same = xs.len() == ys.len();
            for (x, y) in xs.into_iter().zip(ys) {
                if !same {
                    break;
                }
                same = binary(Eq, x, y)? == Value::Bool(true);
            }
            Value::Bool(same == (op == Eq))
        }
        (a @ Value::Variant(..), b @ Value::Variant(..)) => match op {
            Eq => Value::Bool(a == b),
            NotEq => Value::Bool(a != b),
            _ => return Err(RuntimeError::new(format!("{} on an enum", op.as_str()))),
        },
        (Value::Str(a), Value::Str(b)) => match op {
            Eq => Value::Bool(a == b),
            NotEq => Value::Bool(a != b),
            _ => return Err(RuntimeError::new(format!("{} on String", op.as_str()))),
        },
        (Value::Bit(a), Value::Bit(b)) => match op {
            BitAnd => Value::Bit(a & b),
            BitOr => Value::Bit(a | b),
            BitXor => Value::Bit(a ^ b),
            Eq => Value::Bool(a == b),
            NotEq => Value::Bool(a != b),
            _ => return Err(RuntimeError::new(format!("{} on Bit", op.as_str()))),
        },
        (Value::Observable(a), Value::Observable(b)) => Value::Observable(match op {
            Add => a.add(&b),
            Sub => a.add(&b.scale(-1.0)),
            Mul => a.mul(&b).map_err(RuntimeError::new)?,
            _ => return Err(RuntimeError::new(format!("{} on Observable", op.as_str()))),
        }),
        (Value::Float(c), Value::Observable(o)) | (Value::Observable(o), Value::Float(c))
            if op == Mul =>
        {
            Value::Observable(o.scale(c))
        }
        (a, b) => {
            return Err(RuntimeError::new(format!(
                "cannot apply `{}` to {a:?} and {b:?}",
                op.as_str()
            )));
        }
    })
}

/// `a op b` on complex numbers, given as (real, imaginary) parts.
fn complex(op: BinOp, (ar, ai): (f64, f64), (br, bi): (f64, f64)) -> Result<Value> {
    use BinOp::*;
    Ok(match op {
        Add => Value::Complex(ar + br, ai + bi),
        Sub => Value::Complex(ar - br, ai - bi),
        Mul => Value::Complex(ar * br - ai * bi, ar * bi + ai * br),
        Div => {
            let d = br * br + bi * bi;
            Value::Complex((ar * br + ai * bi) / d, (ai * br - ar * bi) / d)
        }
        Eq => Value::Bool(ar == br && ai == bi),
        NotEq => Value::Bool(ar != br || ai != bi),
        _ => {
            return Err(RuntimeError::new(format!(
                "{} on complex numbers",
                op.as_str()
            )));
        }
    })
}

/// A method of a complex number `re + im·i` (`spec/types.md` §1).
fn complex_maths(math: Math, re: f64, im: f64) -> Result<Value> {
    let modulus = re.hypot(im);
    let phase = im.atan2(re);
    Ok(match math {
        Math::Re => Value::Float(re),
        Math::Im => Value::Float(im),
        Math::Abs => Value::Float(modulus),
        Math::Arg => Value::Float(phase),
        Math::Conj => Value::Complex(re, -im),
        Math::Exp => {
            let scale = re.exp();
            Value::Complex(scale * im.cos(), scale * im.sin())
        }
        // The principal root, with a real part that is never negative; computed from the
        // modulus rather than the phase, so `(-4.0 + 0i).sqrt()` is exactly `2.0i`.
        Math::Sqrt => {
            let real = ((modulus + re) / 2.0).sqrt();
            let imaginary = ((modulus - re) / 2.0).sqrt();
            Value::Complex(
                real,
                if im.is_sign_negative() {
                    -imaginary
                } else {
                    imaginary
                },
            )
        }
        _ => return Err(RuntimeError::new(format!("{math:?} on a complex number"))),
    })
}

/// A conversion the checker allowed (`spec/types.md` §4).
fn convert(target: Ty, value: Value) -> Result<Value> {
    let float = |value: &Value| match *value {
        Value::Int(ref v) => Some(v.to_f64()),
        Value::Sized(v, _) => Some(v as f64),
        Value::Float(v) => Some(v),
        Value::F32(v) => Some(f64::from(v)),
        _ => None,
    };
    Ok(match (target, value) {
        (Ty::FLOAT, value) if let Some(x) = float(&value) => Value::Float(x),
        // Rounded to nearest, from a value already a float or an exact one otherwise.
        (Ty::F32, Value::Sized(v, _)) => Value::F32(v as f32),
        (Ty::COMPLEX, Value::Complex(re, im)) => Value::Complex(re, im),
        (Ty::COMPLEX, Value::C32(re, im)) => Value::Complex(f64::from(re), f64::from(im)),
        (Ty::COMPLEX, value) if let Some(x) = float(&value) => Value::Complex(x, 0.0),
        (Ty::C32, Value::Complex(re, im)) => Value::C32(re as f32, im as f32),
        (Ty::C32, Value::Sized(v, _)) => Value::C32(v as f32, 0.0),
        (Ty::C32, value) if let Some(x) = float(&value) => Value::C32(x as f32, 0.0),
        (Ty::F32, value) if let Some(x) = float(&value) => Value::F32(x as f32),
        (Ty::INT, Value::Bit(v) | Value::Bool(v)) => Value::Int(Int::from(i64::from(v))),
        (Ty::INT, Value::Sized(v, _)) => Value::Int(sized::to_int(v)),
        (target, Value::Sized(v, _)) if let Some(w) = target.width() => Value::Sized(v, w),
        (target, Value::Bit(v) | Value::Bool(v)) if let Some(w) = target.width() => {
            Value::Sized(i128::from(v), w)
        }
        (target, Value::Aggregate(bits)) if let Some(w) = target.width() => {
            sized::from_bits(&bits, w)?
        }
        (Ty::BIT, Value::Bool(v)) => Value::Bit(v),
        (Ty::BOOL, Value::Bit(v)) => Value::Bool(v),
        (_, value) => value,
    })
}

fn maths(math: Math, args: &[Value]) -> Result<Value> {
    let float = |i: usize| match args.get(i) {
        Some(Value::Float(v)) => Ok(*v),
        other => Err(RuntimeError::new(format!(
            "expected a Float, found {other:?}"
        ))),
    };
    // Exact, as spec/types.md §4 requires; NaN and infinities have no integer.
    let to_int = |x: f64| -> Result<Value> {
        Int::from_f64(x)
            .map(Value::Int)
            .ok_or_else(|| RuntimeError::new(format!("cannot convert {x} to an Int")))
    };
    if let (Math::Fft | Math::Ifft, Some(Value::Aggregate(items))) = (math, args.first()) {
        let parts = items
            .iter()
            .map(|v| match *v {
                Value::Complex(re, im) => Ok((re, im)),
                Value::C32(re, im) => Ok((f64::from(re), f64::from(im))),
                ref other => Err(RuntimeError::new(format!(
                    "expected a complex number, found {other:?}"
                ))),
            })
            .collect::<Result<Vec<_>>>()?;
        // `c32` values are transformed in `f64` and rounded back.
        let narrow = matches!(items.first(), Some(Value::C32(..)));
        let out = crate::fourier::transform(&parts, math == Math::Ifft);
        return Ok(Value::Aggregate(
            out.into_iter()
                .map(|(re, im)| {
                    if narrow {
                        Value::C32(re as f32, im as f32)
                    } else {
                        Value::Complex(re, im)
                    }
                })
                .collect(),
        ));
    }
    // `Complex::polar(r, theta)`, or `c32::polar` from `f32`s.
    if math == Math::Polar {
        return Ok(match args {
            [Value::Float(r), Value::Float(theta)] => {
                Value::Complex(r * theta.cos(), r * theta.sin())
            }
            [Value::F32(r), Value::F32(theta)] => Value::C32(r * theta.cos(), r * theta.sin()),
            other => {
                return Err(RuntimeError::new(format!(
                    "`polar` takes two floats, not {other:?}"
                )));
            }
        });
    }
    // `c32` maths is `Complex` maths, rounded back.
    if let Some(&Value::C32(re, im)) = args.first() {
        return Ok(match complex_maths(math, f64::from(re), f64::from(im))? {
            Value::Complex(re, im) => Value::C32(re as f32, im as f32),
            Value::Float(v) => Value::F32(v as f32),
            other => other,
        });
    }
    if let Some(&Value::Complex(re, im)) = args.first() {
        return complex_maths(math, re, im);
    }
    // `f32` maths is `Float` maths, rounded back.
    if let Some(Value::F32(_)) = args.first() {
        let widened: Vec<Value> = args
            .iter()
            .map(|a| match *a {
                Value::F32(v) => Value::Float(f64::from(v)),
                ref other => other.clone(),
            })
            .collect();
        return Ok(match maths(math, &widened)? {
            Value::Float(v) => Value::F32(v as f32),
            other => other,
        });
    }
    if let Some(&Value::Sized(a, w)) = args.first() {
        let other = || match args.get(1) {
            Some(&Value::Sized(b, _)) => Ok(b),
            other => Err(RuntimeError::new(format!(
                "expected a `{}`, found {other:?}",
                w.name()
            ))),
        };
        return Ok(match math {
            Math::Abs if a < 0 => sized::neg(a, w)?,
            Math::Abs => Value::Sized(a, w),
            Math::Min => Value::Sized(a.min(other()?), w),
            Math::Max => Value::Sized(a.max(other()?), w),
            Math::Bits => sized::bits(a, w),
            _ => return Err(RuntimeError::new(format!("{math:?} on `{}`", w.name()))),
        });
    }
    if let Some(Value::Int(a)) = args.first() {
        return Ok(Value::Int(match (math, args.get(1)) {
            (Math::Abs, _) => a.abs(),
            (Math::Min, Some(Value::Int(b))) => a.min(b).clone(),
            (Math::Max, Some(Value::Int(b))) => a.max(b).clone(),
            _ => return Err(RuntimeError::new(format!("{math:?} on Int"))),
        }));
    }
    let x = float(0)?;
    Ok(match math {
        Math::Sin => Value::Float(x.sin()),
        Math::Cos => Value::Float(x.cos()),
        Math::Tan => Value::Float(x.tan()),
        Math::Asin => Value::Float(x.asin()),
        Math::Acos => Value::Float(x.acos()),
        Math::Atan => Value::Float(x.atan()),
        Math::Atan2 => Value::Float(x.atan2(float(1)?)),
        Math::Sqrt => Value::Float(x.sqrt()),
        Math::Exp => Value::Float(x.exp()),
        Math::Ln => Value::Float(x.ln()),
        Math::Abs => Value::Float(x.abs()),
        Math::Min => Value::Float(x.min(float(1)?)),
        Math::Max => Value::Float(x.max(float(1)?)),
        Math::Trunc => to_int(x.trunc())?,
        Math::Round => to_int(x.round())?,
        Math::Floor => to_int(x.floor())?,
        Math::Ceil => to_int(x.ceil())?,
        Math::Bits
        | Math::Re
        | Math::Im
        | Math::Arg
        | Math::Conj
        | Math::Polar
        | Math::Fft
        | Math::Ifft => {
            return Err(RuntimeError::new(format!("{math:?} on a Float")));
        }
    })
}

// Expectation values.

/// `<prep| observable |prep> within precision` (`spec/types.md` §3). On a backend that sees
/// the state, exact when the preparation measures nothing, and otherwise the average of the
/// exact value over enough runs for `precision`. On any other backend, estimated by measuring.
#[allow(clippy::too_many_arguments)]
fn expectation<'p>(
    program: &'p Program,
    backend: &'p dyn Backend,
    hosts: Option<&Rc<HostTable<'p>>>,
    prep: &Prep,
    args: Vec<Value>,
    observable: &Observable,
    precision: f64,
    seed: u64,
) -> Result<f64> {
    let mut seeds = SmallRng::seed_from_u64(seed);
    if !backend.exact_expectations() {
        return estimate(
            program, backend, hosts, prep, &args, observable, precision, &mut seeds,
        );
    }
    let mut machine = Machine::new(program, backend, seeds.random()).with_opt_hosts(hosts);
    let qubits = machine.prepare(prep, args.clone())?;
    let first = machine.exact_expectation(observable, &qubits)?;
    if !machine.measured() {
        return Ok(first);
    }
    // Each run's exact value lies within ± the sum of the coefficients of non-identity terms.
    let weight: f64 = observable
        .terms
        .iter()
        .filter(|(_, p)| !p.is_empty())
        .map(|(c, _)| c.abs())
        .sum();
    let runs = runs_for(weight, weight, precision)?;
    let mut total = first;
    for _ in 1..runs {
        let mut machine = Machine::new(program, backend, seeds.random()).with_opt_hosts(hosts);
        let qubits = machine.prepare(prep, args.clone())?;
        total += machine.exact_expectation(observable, &qubits)?;
    }
    Ok(total / runs as f64)
}

/// The two sides of an amplitude, with their arguments.
struct Sides<'p> {
    bra: &'p Prep,
    bra_args: Vec<Value>,
    ket: &'p Prep,
    ket_args: Vec<Value>,
}

/// `<φ|ψ>`, or `<φ| H |ψ>` with an observable (`spec/types.md` §3), as (real, imaginary)
/// parts: ⟨0…0| U_φ† P U_ψ |0…0⟩ summed over the terms P. Exact on a backend that sees the
/// state; otherwise estimated with Hadamard tests.
fn overlap<'p>(
    program: &'p Program,
    backend: &'p dyn Backend,
    hosts: Option<&Rc<HostTable<'p>>>,
    sides: &Sides,
    observable: Option<&Observable>,
    precision: f64,
    seed: u64,
) -> Result<(f64, f64)> {
    let mut seeds = SmallRng::seed_from_u64(seed);
    let identity = [(1.0, Vec::new())];
    let terms = observable.map_or(&identity[..], |o| &o.terms[..]);
    let weight: f64 = terms.iter().map(|(c, _)| c.abs()).sum();
    let (mut re, mut im) = (0.0, 0.0);
    for (coeff, product) in terms {
        let (a, b) = if backend.exact_expectations() {
            let mut machine = Machine::new(program, backend, seeds.random()).with_opt_hosts(hosts);
            let qubits = machine.prepare(sides.ket, sides.ket_args.clone())?;
            machine.paulis(product, &qubits, None)?;
            machine.unprepare(sides.bra, sides.bra_args.clone(), &qubits, None)?;
            let mut amp = NoevComplex::default();
            if unsafe { cabi::noev_rt_zero_amplitude(&mut machine.rt, &mut amp) } {
                (amp.re, amp.im)
            } else {
                return Err(machine.rt.take_error());
            }
        } else {
            let shots = runs_for(coeff.abs(), weight, precision)?;
            let mut part = |imaginary| {
                hadamard_test(
                    program, backend, hosts, sides, product, imaginary, shots, &mut seeds,
                )
            };
            (part(false)?, part(true)?)
        };
        re += coeff * a;
        im += coeff * b;
    }
    Ok((re, im))
}

/// One part of ⟨0…0| U_φ† P U_ψ |0…0⟩ by a Hadamard test, run as one circuit: an extra qubit in
/// \|+⟩ (turned by `adj s` for the imaginary part) controls the whole of U_φ† P U_ψ, and the
/// difference between its outcomes in the X basis is the part.
#[allow(clippy::too_many_arguments)]
fn hadamard_test<'p>(
    program: &'p Program,
    backend: &'p dyn Backend,
    hosts: Option<&Rc<HostTable<'p>>>,
    sides: &Sides,
    product: &[(usize, Pauli)],
    imaginary: bool,
    shots: usize,
    seeds: &mut SmallRng,
) -> Result<f64> {
    let mut builder = Machine::new(program, backend, seeds.random())
        .with_opt_hosts(hosts)
        .with_mode(Mode::Build(Recording::default()));
    let control = builder.allocate()?;
    builder.apply_gate(Gate::H, false, &[], &[control])?;
    if imaginary {
        builder.apply_gate(Gate::S, true, &[], &[control])?;
    }
    let (made, ops) = builder.record_prep(sides.ket, sides.ket_args.clone())?;
    let qubits: Vec<usize> = made
        .iter()
        .map(|_| builder.allocate())
        .collect::<Result<_>>()?;
    builder.replay(ops, &made, &qubits, false, Some(control))?;
    builder.paulis(product, &qubits, Some(control))?;
    builder.unprepare(sides.bra, sides.bra_args.clone(), &qubits, Some(control))?;
    builder.apply_gate(Gate::H, false, &[], &[control])?;
    let Value::Clbit(clbit) = builder.measurement(control)? else {
        unreachable!("measurements are recorded")
    };
    let Mode::Build(recording) = builder.take_mode() else {
        unreachable!("the builder records")
    };
    let Some(counts) = backend.run_circuit(&recording.circuit, shots, seeds.random()) else {
        return Err(RuntimeError::new(
            "this backend can neither read amplitudes nor run circuits to estimate them",
        ));
    };
    if !backend.executes() {
        return Err(RuntimeError::unknown("the program uses an amplitude"));
    }
    let counts = counts.map_err(backend_error)?;
    let (mut zeros, mut ones) = (0i64, 0i64);
    for (bits, count) in counts {
        if (bits >> clbit) & 1 == 0 {
            zeros += count as i64;
        } else {
            ones += count as i64;
        }
    }
    let runs = (zeros + ones).max(1);
    Ok((zeros - ones) as f64 / runs as f64)
}

/// A set of Pauli terms that can be measured together: each qubit is measured in one basis.
struct TermGroup<'o> {
    /// `(index in the preparation, basis)`.
    basis: Vec<(usize, Pauli)>,
    /// `(coefficient, product)`.
    terms: Vec<&'o (f64, Vec<(usize, Pauli)>)>,
}

/// Estimates an expectation value by measuring: terms that agree on each qubit's basis are
/// grouped, and each group is measured over enough runs of the preparation for `precision`, as one
/// circuit when the preparation is one, otherwise run by run. A term's value is the average of
/// ±1, the parity of its qubits' outcomes.
#[allow(clippy::too_many_arguments)]
fn estimate<'p>(
    program: &'p Program,
    backend: &'p dyn Backend,
    hosts: Option<&Rc<HostTable<'p>>>,
    prep: &Prep,
    args: &[Value],
    observable: &Observable,
    precision: f64,
    seeds: &mut SmallRng,
) -> Result<f64> {
    let mut total = 0.0;
    let mut groups: Vec<TermGroup> = Vec::new();
    for term in &observable.terms {
        if term.1.is_empty() {
            total += term.0;
            continue;
        }
        let fits = |group: &TermGroup| {
            term.1
                .iter()
                .all(|&(q, p)| group.basis.iter().all(|&(g, b)| g != q || b == p))
        };
        match groups.iter_mut().find(|g| fits(g)) {
            Some(group) => {
                for &(q, p) in &term.1 {
                    if !group.basis.iter().any(|&(g, _)| g == q) {
                        group.basis.push((q, p));
                    }
                }
                group.terms.push(term);
            }
            None => groups.push(TermGroup {
                basis: term.1.clone(),
                terms: vec![term],
            }),
        }
    }
    let is_circuit = match prep {
        Prep::Ket(_) => true,
        Prep::Call(f, _) => program.functions[f.index()].sampled,
    };
    let part = |group: &TermGroup| group.terms.iter().map(|(c, _)| c.abs()).sum::<f64>();
    let weight: f64 = groups.iter().map(part).sum();
    for group in &groups {
        let shots = runs_for(part(group), weight, precision)?;
        // Outcomes with bit `k` for `group.basis[k]`.
        let mut outcomes = None;
        if is_circuit {
            outcomes = measure_as_circuit(
                program,
                backend,
                hosts,
                prep,
                args,
                &group.basis,
                shots,
                seeds,
            )?;
        }
        let outcomes = match outcomes {
            Some(outcomes) => outcomes,
            None if !backend.executes() => {
                return Err(RuntimeError::unknown(
                    "the program uses an expectation value whose preparation is not a circuit",
                ));
            }
            None => {
                let mut counts: std::collections::BTreeMap<u64, usize> = Default::default();
                for _ in 0..shots {
                    let mut machine =
                        Machine::new(program, backend, seeds.random()).with_opt_hosts(hosts);
                    let qubits = machine.prepare(prep, args.to_vec())?;
                    let mut bits = 0u64;
                    for (k, value) in machine
                        .measure_basis(&qubits, &group.basis)?
                        .iter()
                        .enumerate()
                    {
                        if *value == Value::Bit(true) {
                            bits |= 1 << k;
                        }
                    }
                    *counts.entry(bits).or_default() += 1;
                }
                counts.into_iter().collect()
            }
        };
        let runs: usize = outcomes.iter().map(|&(_, c)| c).sum();
        for &&(coeff, ref product) in &group.terms {
            let mask = product.iter().fold(0u64, |mask, &(q, _)| {
                let k = group
                    .basis
                    .iter()
                    .position(|&(g, _)| g == q)
                    .expect("in the group");
                mask | 1 << k
            });
            let sum: i64 = outcomes
                .iter()
                .map(|&(bits, count)| {
                    let sign = if (bits & mask).count_ones() % 2 == 0 {
                        1
                    } else {
                        -1
                    };
                    sign * count as i64
                })
                .sum();
            if runs > 0 {
                total += coeff * sum as f64 / runs as f64;
            }
        }
    }
    if !backend.executes() {
        return Err(RuntimeError::unknown(
            "the program uses an expectation value",
        ));
    }
    Ok(total)
}

/// Records the preparation followed by measurements in `basis` as one circuit and runs it.
/// `None` if it cannot be recorded or the backend does not take it, so it runs run by run.
#[allow(clippy::too_many_arguments)]
fn measure_as_circuit<'p>(
    program: &'p Program,
    backend: &'p dyn Backend,
    hosts: Option<&Rc<HostTable<'p>>>,
    prep: &Prep,
    args: &[Value],
    basis: &[(usize, Pauli)],
    shots: usize,
    seeds: &mut SmallRng,
) -> Result<Option<Vec<(u64, usize)>>> {
    let mut builder = Machine::new(program, backend, seeds.random())
        .with_opt_hosts(hosts)
        .with_mode(Mode::Build(Recording::default()));
    let Ok(qubits) = builder.prepare(prep, args.to_vec()) else {
        return Ok(None);
    };
    let clbits: Vec<usize> = builder
        .measure_basis(&qubits, basis)?
        .iter()
        .map(|v| match v {
            Value::Clbit(k) => *k,
            _ => unreachable!("measurements are recorded"),
        })
        .collect();
    if builder.needs_values() {
        return Ok(None);
    }
    let Mode::Build(recording) = builder.take_mode() else {
        unreachable!("the builder records")
    };
    if recording.circuit.clbits > 64 {
        return Ok(None);
    }
    let Some(counts) = backend.run_circuit(&recording.circuit, shots, seeds.random()) else {
        return Ok(None);
    };
    let counts = counts.map_err(backend_error)?;
    let outcomes = counts
        .into_iter()
        .map(|(bits, count)| {
            let picked = clbits
                .iter()
                .enumerate()
                .fold(0u64, |acc, (k, &c)| acc | ((bits >> c) & 1) << k);
            (picked, count)
        })
        .collect();
    Ok(Some(outcomes))
}

impl Machine<'_> {
    /// Measures the preparation's qubits `basis` names, each in its basis, consuming them:
    /// `Bit`s, or while recording, the classical bits they go into.
    fn measure_basis(&mut self, qubits: &[usize], basis: &[(usize, Pauli)]) -> Result<Vec<Value>> {
        let mut values = Vec::with_capacity(basis.len());
        for &(index, pauli) in basis {
            let Some(&qubit) = qubits.get(index) else {
                return Err(RuntimeError::new(format!(
                    "the observable acts on qubit {index}, but the preparation has {} qubit{}",
                    qubits.len(),
                    if qubits.len() == 1 { "" } else { "s" }
                )));
            };
            // Into the Z basis: X by H, Y by S† then H.
            let gates: &[(Gate, bool)] = match pauli {
                Pauli::X => &[(Gate::H, false)],
                Pauli::Y => &[(Gate::S, true), (Gate::H, false)],
                Pauli::Z => &[],
            };
            for &(gate, adjoint) in gates {
                self.apply_gate(gate, adjoint, &[], &[qubit])?;
            }
            values.push(self.measurement(qubit)?);
        }
        Ok(values)
    }

    /// Runs a preparation, returning its qubits in order.
    fn prepare(&mut self, prep: &Prep, args: Vec<Value>) -> Result<Vec<usize>> {
        let value = match prep {
            Prep::Ket(state) => {
                let mut qubits = Vec::new();
                for label in noev_syntax::state::labels(state) {
                    let qubit = self.allocate()?;
                    for &gate in noev_ir::ir::label_gates(label) {
                        self.apply_gate(gate, false, &[], &[qubit])?;
                    }
                    qubits.push(Value::Qubit(qubit));
                }
                Value::Aggregate(qubits)
            }
            Prep::Call(func, _) => self.call(*func, args)?,
        };
        let mut qubits = Vec::new();
        value.qubits(&mut qubits);
        Ok(qubits)
    }

    fn exact_expectation(&mut self, observable: &Observable, qubits: &[usize]) -> Result<f64> {
        if observable.width() > qubits.len() {
            return Err(RuntimeError::new(format!(
                "the observable acts on qubit {}, but the preparation has {} qubit{}",
                observable.width() - 1,
                qubits.len(),
                if qubits.len() == 1 { "" } else { "s" }
            )));
        }
        let factor_vecs: Vec<Vec<NoevPauliFactor>> = observable
            .terms
            .iter()
            .map(|(_, product)| {
                product
                    .iter()
                    .map(|&(i, p)| NoevPauliFactor {
                        qubit: NoevQubit(qubits[i]),
                        pauli: match p {
                            Pauli::X => 0,
                            Pauli::Y => 1,
                            Pauli::Z => 2,
                        },
                    })
                    .collect()
            })
            .collect();
        let terms: Vec<NoevPauliTerm> = observable
            .terms
            .iter()
            .zip(&factor_vecs)
            .map(|((coeff, _), factors)| NoevPauliTerm {
                coeff: *coeff,
                factors: if factors.is_empty() {
                    std::ptr::null()
                } else {
                    factors.as_ptr()
                },
                len: factors.len(),
            })
            .collect();
        let mut out = 0.0;
        if unsafe {
            cabi::noev_rt_expectation_exact(&mut self.rt, terms.as_ptr(), terms.len(), &mut out)
        } {
            Ok(out)
        } else {
            Err(self.rt.take_error())
        }
    }
}

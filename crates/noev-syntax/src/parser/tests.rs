use crate::ast::*;
use crate::parser::parse;

/// Renders a pattern.
fn pat(ast: &Ast, id: PatId) -> String {
    let list = |l: List<PatId>| {
        ast.list(l)
            .iter()
            .map(|&p| pat(ast, p))
            .collect::<Vec<_>>()
            .join(" ")
    };
    match ast.pat(id).kind {
        PatKind::Name(n) => ast.name(n).into(),
        PatKind::Wildcard => "_".into(),
        PatKind::Tuple(l) => format!("(tuple {})", list(l)),
        PatKind::Array(l) => format!("(array {})", list(l)),
        PatKind::Or(l) => format!("(or {})", list(l)),
        PatKind::Literal(PatLiteral::Int(v)) => v.to_string(),
        PatKind::Literal(PatLiteral::Bool(v)) => v.to_string(),
        PatKind::Literal(PatLiteral::Str(v)) => format!("{:?}", ast.name(v)),
        PatKind::Variant { path, data } => {
            let path: Vec<&str> = ast.list(path).iter().map(|&s| ast.name(s)).collect();
            let path = path.join("::");
            match data {
                PatData::None => path,
                PatData::Tuple(l) => format!("({path} {})", list(l)),
                PatData::Fields { fields, rest } => {
                    let fields: Vec<String> = ast
                        .list(fields)
                        .iter()
                        .map(|f| match f.pat {
                            Some(p) => format!("{}:{}", ast.name(f.name), pat(ast, p)),
                            None => ast.name(f.name).into(),
                        })
                        .collect();
                    let rest = if rest { " .." } else { "" };
                    format!("({path} {{{}{rest}}})", fields.join(" "))
                }
            }
        }
    }
}

/// Renders an expression as an S-expression, for checking structure and precedence.
fn sexp(ast: &Ast, source: &str, id: ExprId) -> String {
    let e = |id| sexp(ast, source, id);
    let list = |l: List<ExprId>| {
        ast.list(l)
            .iter()
            .map(|&id| sexp(ast, source, id))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let expr = ast.expr(id);
    match expr.kind {
        ExprKind::Error => "<error>".into(),
        ExprKind::Int(v) => v.to_string(),
        ExprKind::BigInt => expr.span.text(source).into(),
        ExprKind::Float(v) => format!("{v:?}"),
        ExprKind::Imag(v) => format!("{v:?}i"),
        ExprKind::Bool(v) => v.to_string(),
        ExprKind::Ket { .. } => expr.span.text(source).into(),
        ExprKind::Str(parts) => {
            let parts: Vec<String> = ast
                .list(parts)
                .iter()
                .map(|part| match part {
                    StrPart::Text(t) => format!("{:?}", ast.name(*t)),
                    StrPart::Value { expr, spec } => {
                        let spec =
                            spec.map_or(String::new(), |s| format!(":{}", s.span.text(source)));
                        format!("{}{spec}", e(*expr))
                    }
                })
                .collect();
            format!("(str {})", parts.join(" "))
        }
        ExprKind::Name(s) => ast.name(s).into(),
        ExprKind::Path(p) => ast
            .list(p)
            .iter()
            .map(|&s| ast.name(s))
            .collect::<Vec<_>>()
            .join("::"),
        ExprKind::Unit => "()".into(),
        ExprKind::Tuple(l) => format!("(tuple {})", list(l)),
        ExprKind::Array(l) => format!("(array {})", list(l)),
        ExprKind::ArrayRepeat { value, count } => format!("(repeat {} {})", e(value), e(count)),
        ExprKind::StructLit { path, fields } => {
            let fields: Vec<String> = ast
                .list(fields)
                .iter()
                .map(|f| match f.value {
                    Some(v) => format!("{}: {}", ast.name(f.name), e(v)),
                    None => ast.name(f.name).into(),
                })
                .collect();
            format!("(struct {} {})", e(path), fields.join(" "))
        }
        ExprKind::Field { base, name } => format!("(. {} {})", e(base), ast.name(name)),
        ExprKind::TupleIndex { base, index } => format!("(. {} {index})", e(base)),
        ExprKind::Index { base, index } => format!("(index {} {})", e(base), e(index)),
        ExprKind::Call { callee, args } => format!("(call {} {})", e(callee), list(args)),
        ExprKind::MethodCall {
            receiver,
            method,
            args,
        } => format!(
            "(method {} {} {})",
            e(receiver),
            ast.name(method),
            list(args)
        ),
        ExprKind::Unary { op, operand } => format!("({op:?} {})", e(operand)),
        ExprKind::Binary { op, lhs, rhs } => format!("({} {} {})", op.as_str(), e(lhs), e(rhs)),
        ExprKind::Own { kind, place } => format!("({} {})", kind.as_str(), e(place)),
        ExprKind::Adj(call) => format!("(adj {})", e(call)),
        ExprKind::Try(inner) => format!("(? {})", e(inner)),
        ExprKind::Closure {
            is_move,
            params,
            body,
            ..
        } => {
            let ps: Vec<_> = ast
                .list(params)
                .iter()
                .map(|p| ast.name(p.name).to_string())
                .collect();
            let mv = if is_move { "mv " } else { "" };
            format!("({mv}|{}| {})", ps.join(", "), e(body))
        }
        ExprKind::Overlap {
            bra,
            ket,
            observable,
            ..
        } => match observable {
            Some(o) => format!("(transition {} {} {})", e(bra), e(o), e(ket)),
            None => format!("(amplitude {} {})", e(bra), e(ket)),
        },
        ExprKind::PrepTest { prep, operand } => format!("(test {} {})", e(prep), e(operand)),
        ExprKind::BraTest { state, operand, .. } => {
            format!("(test {} {})", state.text(source), e(operand))
        }
        ExprKind::Expectation {
            prep,
            observable,
            precision: Some(p),
        } => format!("(expect {} {} within {})", e(prep), e(observable), e(p)),
        ExprKind::Expectation {
            prep, observable, ..
        } => {
            format!("(expect {} {})", e(prep), e(observable))
        }
        ExprKind::Block(_) => "(block)".into(),
        ExprKind::If {
            cond, otherwise, ..
        } => match otherwise {
            Some(o) => format!("(if {} {})", e(cond), e(o)),
            None => format!("(if {})", e(cond)),
        },
        ExprKind::While { cond, .. } => format!("(while {})", e(cond)),
        ExprKind::Loop(_) => "(loop)".into(),
        ExprKind::Sample { shots, .. } => format!("(sample {})", e(shots)),
        ExprKind::Match { scrutinee, arms } => {
            let arms: Vec<String> = ast
                .list(arms)
                .iter()
                .map(|arm| format!("({} {})", pat(ast, arm.pat), e(arm.body)))
                .collect();
            format!("(match {} {})", e(scrutinee), arms.join(" "))
        }
        ExprKind::For {
            var,
            start,
            end,
            inclusive,
            ..
        } => {
            if inclusive {
                format!("(for= {} {} {})", ast.name(var), e(start), e(end))
            } else {
                format!("(for {} {} {})", ast.name(var), e(start), e(end))
            }
        }
        ExprKind::ForEach { var, iter, .. } => {
            format!("(foreach {} {})", ast.name(var), e(iter))
        }
        ExprKind::Ctrl { controls, .. } => {
            let cs: Vec<String> = ast
                .list(controls)
                .iter()
                .map(|c| {
                    if c.negated {
                        format!("!{}", e(c.expr))
                    } else {
                        e(c.expr)
                    }
                })
                .collect();
            format!("(ctrl {})", cs.join(" "))
        }
        ExprKind::With { .. } => "(with)".into(),
        ExprKind::Unsafe(_) => "(unsafe)".into(),
    }
}

/// Parses `fn main() { <stmt> }` and renders the statement's expression.
fn expr(stmt: &str) -> String {
    let source = format!("fn main() {{\n{stmt}\n}}");
    let parsed = parse(&source);
    assert!(
        parsed.diagnostics.is_empty(),
        "{stmt}: {:?}",
        parsed.diagnostics
    );
    let ast = &parsed.ast;
    let ItemKind::Fn(f) = ast.item(ast.list(ast.root)[0]).kind else {
        panic!("expected a function")
    };
    let body = ast.block(ast.function(f).body.unwrap());
    let stmts = ast.list(body.stmts);
    assert_eq!(stmts.len(), 1, "{stmt}: expected one statement");
    match ast.stmt(stmts[0]).kind {
        StmtKind::Expr { expr, .. } => sexp(ast, &source, expr),
        StmtKind::Let { init, .. } => sexp(ast, &source, init),
        StmtKind::Assign { place, value, .. } => {
            format!(
                "(= {} {})",
                sexp(ast, &source, place),
                sexp(ast, &source, value)
            )
        }
        other => format!("{other:?}"),
    }
}

fn errors(source: &str) -> Vec<String> {
    parse(source)
        .diagnostics
        .into_iter()
        .map(|d| d.message)
        .collect()
}

/// Each import of the first item, which must be a `use`, as `path`, `path as alias` or
/// `path::*`.
fn imports(source: &str) -> Vec<String> {
    let parsed = parse(source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ast = &parsed.ast;
    let ItemKind::Use(imports) = ast.item(ast.list(ast.root)[0]).kind else {
        panic!("not a `use`");
    };
    ast.list(imports)
        .iter()
        .map(|i| {
            let path: Vec<&str> = ast.list(i.path).iter().map(|&s| ast.name(s)).collect();
            let mut text = path.join("::");
            if i.glob {
                text.push_str("::*");
            }
            if let Some(alias) = i.alias {
                text = format!("{text} as {}", ast.name(alias));
            }
            text
        })
        .collect()
}

#[test]
fn use_trees_are_flattened() {
    assert_eq!(imports("use std::observables::P"), ["std::observables::P"]);
    assert_eq!(
        imports("use qlib::qft::qft as fourier"),
        ["qlib::qft::qft as fourier"]
    );
    assert_eq!(imports("use pkg::ansatz::*"), ["pkg::ansatz::*"]);
    assert_eq!(
        imports("use std::observables::{self, P, PX as X}"),
        [
            "std::observables",
            "std::observables::P",
            "std::observables::PX as X"
        ]
    );
    assert_eq!(
        imports("use a::{b::{c, d::*}, e as _,\n f,\n}"),
        ["a::b::c", "a::b::d::*", "a::e as _", "a::f"]
    );
    assert_eq!(imports("use super::helpers"), ["super::helpers"]);
}

#[test]
fn visibilities() {
    let parsed = parse(
        "pub struct R {\n pub(pkg) size: Int\n qubits: Qubit\n pub(super) fn new() {}\n}\n\
         pub(in pkg::a) fn f() {}\npub(self) fn g() {}\npub use a::b",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ast = &parsed.ast;
    let items: Vec<&Item> = ast.list(ast.root).iter().map(|&i| ast.item(i)).collect();
    assert_eq!(items[0].vis, Vis::Pub);
    let ItemKind::Struct {
        fields, methods, ..
    } = items[0].kind
    else {
        panic!("not a struct");
    };
    let fields: Vec<Vis> = ast.list(fields).iter().map(|f| f.vis).collect();
    assert_eq!(fields, [Vis::Pkg, Vis::Private]);
    assert_eq!(ast.function(ast.list(methods)[0]).vis, Vis::Super);
    let Vis::In { path, .. } = items[1].vis else {
        panic!("not `pub(in …)`");
    };
    let path: Vec<&str> = ast.list(path).iter().map(|&s| ast.name(s)).collect();
    assert_eq!(path, ["pkg", "a"]);
    let ItemKind::Fn(f) = items[1].kind else {
        panic!("not a function");
    };
    assert_eq!(ast.function(f).vis, items[1].vis);
    assert_eq!(items[2].vis, Vis::Private);
    assert_eq!(items[3].vis, Vis::Pub);
}

#[test]
fn arithmetic_precedence() {
    assert_eq!(expr("a + b * c"), "(+ a (* b c))");
    assert_eq!(expr("a - b - c"), "(- (- a b) c)");
    assert_eq!(expr("-a * b"), "(* (Neg a) b)");
    assert_eq!(expr("a | b ^ c & d << 1"), "(| a (^ b (& c (<< d 1))))");
}

#[test]
fn logic_precedence() {
    assert_eq!(expr("a and b or c"), "(or (and a b) c)");
    assert_eq!(expr("not a == b"), "(Not (== a b))");
    assert_eq!(expr("a < b and not c"), "(and (< a b) (Not c))");
}

#[test]
fn postfix_chains() {
    assert_eq!(expr("q.h().s()"), "(method (method q h ) s )");
    assert_eq!(
        expr("e.state.ry(e.angle)"),
        "(method (. e state) ry (. e angle))"
    );
    assert_eq!(expr("r[i + 1].x()"), "(method (index r (+ i 1)) x )");
    assert_eq!(expr("p.0.1"), "(. (. p 0) 1)");
    assert_eq!(expr("Float::PI / Float(n)"), "(/ Float::PI (call Float n))");
}

#[test]
fn ownership_words() {
    assert_eq!(
        expr("mv e.state.measure()"),
        "(method (mv (. e state)) measure )"
    );
    assert_eq!(expr("bump(mut n)"), "(call bump (mut n))");
    assert_eq!(expr("peek(ref n)"), "(call peek (ref n))");
    assert_eq!(
        expr("(mv a.measure(), mv b.measure())"),
        "(tuple (method (mv a) measure ) (method (mv b) measure ))"
    );
    assert_eq!(expr("adj q.s()"), "(adj (method q s ))");
}

#[test]
fn contextual_keywords_as_names() {
    assert_eq!(expr("let adj = 3"), "3");
    assert_eq!(expr("adj + 1"), "(+ adj 1)");
    assert_eq!(expr("mv(x)"), "(call mv x)");
}

#[test]
fn literals_and_compounds() {
    assert_eq!(expr("|+0->"), "|+0->");
    assert_eq!(expr("0xff + 0b10 + 1_000"), "(+ (+ 255 2) 1000)");
    assert_eq!(expr("2.5e6"), "2500000.0");
    assert_eq!(expr("[|0>; 3]"), "(repeat |0> 3)");
    assert_eq!(expr("[1, 2]"), "(array 1 2)");
    assert_eq!(expr("()"), "()");
    assert_eq!(
        expr("Experiment { angle, state: |0> }"),
        "(struct Experiment angle state: |0>)"
    );
}

#[test]
fn control_flow() {
    assert_eq!(
        expr("if x { a } else if y { b } else { c }"),
        "(if x (if y (block)))"
    );
    assert_eq!(expr("for i in 0..n - 1 { }"), "(for i 0 (- n 1))");
    assert_eq!(expr("ctrl a, r[0] { b.x() }"), "(ctrl a (index r 0))");
    assert_eq!(expr("with { f(a) } do { g(b) }"), "(with)");
    assert_eq!(expr("unsafe { mv q.release() }"), "(unsafe)");
}

#[test]
fn struct_literal_not_allowed_in_conditions() {
    assert_eq!(expr("if x { y }"), "(if x)");
    assert_eq!(expr("while done { }"), "(while done)");
    assert_eq!(expr("sample n * 2 { bell() }"), "(sample (* n 2))");
}

#[test]
fn bras() {
    assert_eq!(expr("<1| mv q"), "(test <1| (mv q))");
    assert_eq!(expr("<1| mv q and ok"), "(and (test <1| (mv q)) ok)");
    assert_eq!(expr("<+| Z(0) |+>"), "(expect |+> (call Z 0))");
    assert_eq!(
        expr("<a(t)| Z(0) |a(t)> within 0.01 * 2.0"),
        "(* (expect (call a t) (call Z 0) within 0.01) 2.0)"
    );
    assert_eq!(
        expr("<+| Z(0) |+> within e"),
        "(expect |+> (call Z 0) within e)"
    );
    assert_eq!(expr("<+-| Z(0) |+->"), "(expect |+-> (call Z 0))");
    assert_eq!(
        expr("<ansatz(t)| -1.0 * Z(0) + X(1) |ansatz(t)>"),
        "(expect (call ansatz t) (+ (* (Neg 1.0) (call Z 0)) (call X 1)))"
    );
}

#[test]
fn different_sides_make_transition_values_and_amplitudes() {
    assert_eq!(
        expr("<a(1)| Z(0) |a(2)>"),
        "(transition (call a 1) (call Z 0) (call a 2))"
    );
    assert_eq!(expr("<+| Z(0) |0>"), "(transition <+| (call Z 0) |0>)");
    assert_eq!(expr("<0|+>"), "(amplitude <0| |+>)");
    assert_eq!(expr("<bell()|00>"), "(amplitude (call bell ) |00>)");
    assert_eq!(expr("<a(1)|a(2)>"), "(amplitude (call a 1) (call a 2))");
    assert_eq!(
        expr("<0| X(0) |p()>"),
        "(transition <0| (call X 0) (call p ))"
    );
}

#[test]
fn line_breaks_end_statements() {
    let source = "fn f() {\n let a = b\n -c\n let d = e >\n f\n let g = <p()| Z(0) |p()>\n h()\n}";
    let parsed = parse(source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ast = &parsed.ast;
    let ItemKind::Fn(f) = ast.item(ast.list(ast.root)[0]).kind else {
        panic!()
    };
    let body = ast.block(ast.function(f).body.unwrap());
    assert_eq!(ast.list(body.stmts).len(), 5);
}

#[test]
fn items() {
    let source = "struct Pair {\n a: Qubit, b: Qubit\n fn swap(mut self) -> mut Self { mut self }\n}\nunsafe rev fn f(x: mut [Qubit; 4]) {}\ntrait T { type R\n fn m(mv self) -> Self::R }\nimpl T for Pair { type R = Int\n fn m(mv self) -> Int { 0 } }";
    let parsed = parse(source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ast = &parsed.ast;
    let items = ast.list(ast.root);
    assert_eq!(items.len(), 4);
    let ItemKind::Struct {
        fields, methods, ..
    } = ast.item(items[0]).kind
    else {
        panic!()
    };
    assert_eq!((fields.len(), methods.len()), (2, 1));
    let method = ast.function(ast.list(methods)[0]);
    assert_eq!(method.receiver.map(|r| r.kind), Some(OwnKind::Mut));
    let ItemKind::Fn(f) = ast.item(items[1]).kind else {
        panic!()
    };
    let f = ast.function(f);
    assert!(f.is_unsafe && f.is_rev && !f.is_circuit);
    let parsed = parse("circuit fn a() {}\nrev circuit fn b() {}\nfn circuit() {}");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let fns = parsed.ast.all_fns();
    assert!(fns[0].is_circuit && fns[1].is_circuit && fns[1].is_rev && !fns[2].is_circuit);
}

#[test]
fn generic_types() {
    let parsed = parse("fn f(d: Distribution<(Bit, Bit)>, e: Distribution<Distribution<Int>>) {}");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let kinds: Vec<bool> = parsed
        .ast
        .all_types()
        .iter()
        .map(|t| matches!(t.kind, TypeKind::Generic { .. }))
        .collect();
    assert_eq!(kinds.iter().filter(|&&g| g).count(), 3);
}

#[test]
fn helpful_errors() {
    assert_eq!(
        errors("fn f() { a && b }"),
        ["Noev writes logical and as `and`"]
    );
    assert_eq!(
        errors("fn f() { a || b }"),
        ["Noev writes logical or as `or`"]
    );
    assert_eq!(
        errors("fn f() { !a }"),
        ["Noev writes logical not as `not`"]
    );
    assert_eq!(
        errors("fn f() { a < b < c }"),
        ["comparisons cannot be chained"]
    );
    assert_eq!(
        errors("struct S { fn m(self) {} }"),
        ["say how the method takes `self`"]
    );
    assert_eq!(
        errors("extern fn f(x: Float) -> Float\nfn g() {}"),
        Vec::<String>::new()
    );
    assert_eq!(
        errors(
            "extern \"C\" { fn erf(x: Float) -> Float }\n\
             extern \"C\" struct Point { x: Float, y: Float }\n\
             extern \"C\" fn cb(x: Float) -> Float { x }\n\
             fn use_fp(f: extern \"C\" fn(Float) -> Float) {}"
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        errors("extern \"Fortran\" { fn f() }"),
        ["unsupported extern ABI \"Fortran\"; only `\"C\"` is supported"]
    );
    assert_eq!(
        errors("fn f(x: Int) -> Float { x as Float }"),
        ["Noev has no `as` casts"]
    );
    assert_eq!(
        errors("pub impl Shape for S {}"),
        ["an `impl` block cannot be marked `pub`"]
    );
    assert_eq!(
        errors("enum E { pub A }"),
        ["a variant cannot be marked `pub`"]
    );
    assert_eq!(
        errors("enum E { A { pub x: Int } }"),
        ["a variant's field cannot be marked `pub`"]
    );
    assert_eq!(
        errors("pub(crate) fn f() {}"),
        ["expected `pkg`, `super`, `self` or `in` and a module's path, found `crate`"]
    );
    assert_eq!(
        errors("use a::{b, 3}"),
        ["expected a name to import, found `3`"]
    );
    assert_eq!(
        errors("fn g() { let extern = 1 }"),
        ["`extern` is a reserved keyword and cannot be used as a name"]
    );
}

#[test]
fn recovers_and_reports_every_error() {
    let errs = errors("fn f() {\n let = 1\n let b = )\n}\nfn g() { h( }");
    assert_eq!(errs.len(), 3, "{errs:?}");
}

#[test]
fn ui_tests_parse_cleanly() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/ui");
    let mut stack = vec![std::path::PathBuf::from(dir)];
    let mut count = 0;
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            stack.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else if path.extension().is_some_and(|e| e == "nv") {
            let source = std::fs::read_to_string(&path).unwrap();
            let parsed = parse(&source);
            assert!(
                parsed.diagnostics.is_empty(),
                "{}: {:?}",
                path.display(),
                parsed.diagnostics
            );
            count += 1;
        }
    }
    assert!(count > 0);
}

#[test]
fn string_literals() {
    assert_eq!(expr(r#""plain""#), r#"(str "plain")"#);
    assert_eq!(expr(r#""a\tb\n\"q\" \u{3B8}""#), r#"(str "a\tb\n\"q\" θ")"#);
    assert_eq!(
        expr(r#""x = {x}, y = {y:.3}""#),
        r#"(str "x = " x ", y = " y:.3)"#
    );
    assert_eq!(expr(r#""{{literal}""#), r#"(str "{literal}")"#);
    assert_eq!(expr(r#""a } b""#), r#"(str "a } b")"#);
    assert_eq!(expr(r#""{Float::PI:>10.4}""#), r#"(str Float::PI:>10.4)"#);
    assert_eq!(
        expr(r#""{d.probability((1, 1)):.3}""#),
        r#"(str (method d probability (tuple 1 1)):.3)"#
    );
    assert_eq!(expr(r#""{f("}")}""#), r#"(str (call f (str "}")))"#);
    assert_eq!(expr(r#""{m:*^08b}""#), r#"(str m:*^08b)"#);
}

#[test]
fn string_errors() {
    assert_eq!(errors(r#"fn f() { "a {} b" }"#), ["empty interpolation"]);
    assert_eq!(errors(r#"fn f() { "{x:q}" }"#), ["invalid format spec `q`"]);
    assert_eq!(errors(r#"fn f() { "\q" }"#), ["unknown escape"]);
    assert_eq!(errors(r#"fn f() { "\u{zz}" }"#), ["invalid Unicode escape"]);
    assert_eq!(errors(r#"fn f() { "{x y}" }"#).len(), 1);
}

#[test]
fn match_and_patterns() {
    assert_eq!(
        expr("match b { Basis::X => 1, Basis::Y => 2, _ => 3 }"),
        "(match b (Basis::X 1) (Basis::Y 2) (_ 3))"
    );
    assert_eq!(
        expr("match o {\n    Some(q) => q\n    None => 0\n}"),
        "(match o ((Some q) q) (None 0))"
    );
    assert_eq!(
        expr("match r { Outcome::Retry { attempts, by: (a, _), .. } => attempts, n => n }"),
        "(match r ((Outcome::Retry {attempts:attempts by:(tuple a _) ..}) attempts) (n n))"
    );
    assert_eq!(
        expr("match n { 0 => \"none\", -1 => \"minus\", _ => \"some\" }"),
        "(match n (0 (str \"none\")) (-1 (str \"minus\")) (_ (str \"some\")))"
    );
    // A struct literal is allowed in an arm, not in the scrutinee.
    assert_eq!(
        expr("match t { true => P { x: 1 }, false => p }"),
        "(match t (true (struct P x: 1)) (false p))"
    );
}

#[test]
fn enums() {
    let source = "enum Outcome {\n    Success(Bit),\n    Retry { attempts: Int },\n    Failed\n\n    fn ok(ref self) -> Bool { true }\n}\n";
    let parsed = parse(source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ast = &parsed.ast;
    let ItemKind::Enum {
        name,
        variants,
        methods,
        ..
    } = ast.item(ast.list(ast.root)[0]).kind
    else {
        panic!("an enum");
    };
    assert_eq!(ast.name(name), "Outcome");
    let kinds: Vec<String> = ast
        .list(variants)
        .iter()
        .map(|v| match v.data {
            VariantData::Unit => ast.name(v.name).to_string(),
            VariantData::Tuple(t) => format!("{}({})", ast.name(v.name), t.len()),
            VariantData::Fields(f) => format!("{}{{{}}}", ast.name(v.name), f.len()),
        })
        .collect();
    assert_eq!(kinds, ["Success(1)", "Retry{1}", "Failed"]);
    assert_eq!(methods.len(), 1);
}

/// A generic parameter list as text: `T: A + B<X = Y>` and `const N` for each.
fn generics_text(ast: &Ast, generics: Generics) -> String {
    let bound_text = |b: &Bound| {
        let path: Vec<&str> = ast.list(b.path).iter().map(|&s| ast.name(s)).collect();
        let args: Vec<String> = ast
            .list(b.args)
            .iter()
            .map(|a| match *a {
                BoundArg::Type(t) => format!("{:?}", ast.ty(t).kind).chars().take(4).collect(),
                BoundArg::Assoc { name, .. } => format!("{} = _", ast.name(name)),
            })
            .collect();
        if args.is_empty() {
            path.join("::")
        } else {
            format!("{}<{}>", path.join("::"), args.join(", "))
        }
    };
    let bounds_text = |l: List<Bound>| {
        ast.list(l)
            .iter()
            .map(bound_text)
            .collect::<Vec<_>>()
            .join(" + ")
    };
    let mut parts: Vec<String> = ast
        .list(generics.params)
        .iter()
        .map(|p| match p.kind {
            GenericKind::Size { default, .. } => {
                if default.is_some() {
                    format!("const {} = _", ast.name(p.name))
                } else {
                    format!("const {}", ast.name(p.name))
                }
            }
            GenericKind::Type { bounds, default } if bounds.is_empty() => {
                if default.is_some() {
                    format!("{} = _", ast.name(p.name))
                } else {
                    ast.name(p.name).to_string()
                }
            }
            GenericKind::Type { bounds, default } => {
                let base = format!("{}: {}", ast.name(p.name), bounds_text(bounds));
                if default.is_some() {
                    format!("{base} = _")
                } else {
                    base
                }
            }
        })
        .collect();
    for w in ast.list(generics.wheres) {
        match w.kind {
            WherePredKind::Bounds(bounds) => parts.push(format!(
                "where {}: {}",
                ast.name(w.name),
                bounds_text(bounds)
            )),
            WherePredKind::Eq(_) => parts.push(format!("where {} == _", ast.name(w.name))),
        }
    }
    parts.join(", ")
}

#[test]
fn generic_items() {
    let parsed = parse(
        "fn zip<T, U: Copy + Measure<Result = Bit>, const N: Int>(a: [T; N]) -> [T; N]\n\
         where\n T: Copy,\n{ mv a }\n\
         struct Pair<T, U> { a: T, b: U }\n\
         enum Option<T> { Some(T), None }\n\
         trait Oracle<const N: Int> {\n type Result: Copy\n rev fn apply(ref self, r: mut [Qubit; N])\n}\n\
         impl<T: Measure> Oracle<4> for Pair<T, T> where T: Copy {}",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ast = &parsed.ast;
    let items: Vec<&Item> = ast.list(ast.root).iter().map(|&i| ast.item(i)).collect();
    let ItemKind::Fn(f) = items[0].kind else {
        panic!()
    };
    assert_eq!(
        generics_text(ast, ast.function(f).generics),
        "T, U: Copy + Measure<Result = _>, const N, where T: Copy"
    );
    let ItemKind::Struct { generics, .. } = items[1].kind else {
        panic!()
    };
    assert_eq!(generics_text(ast, generics), "T, U");
    let ItemKind::Enum { generics, .. } = items[2].kind else {
        panic!()
    };
    assert_eq!(generics_text(ast, generics), "T");
    let ItemKind::Trait {
        generics, types, ..
    } = items[3].kind
    else {
        panic!()
    };
    assert_eq!(generics_text(ast, generics), "const N");
    assert_eq!(ast.name(ast.list(types)[0].name), "Result");
    let ItemKind::Impl {
        generics,
        bound,
        ty,
        ..
    } = items[4].kind
    else {
        panic!()
    };
    assert_eq!(generics_text(ast, generics), "T: Measure, where T: Copy");
    assert_eq!(ast.list(bound.args).len(), 1);
    assert!(matches!(ast.ty(ty).kind, TypeKind::Generic { .. }));
}

#[test]
fn sizes_and_type_arguments() {
    let parsed = parse("fn f(r: [Qubit; N], g: Register<8>) { swap::<Int>((1, 2))\n qft::<8>(r) }");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ast = &parsed.ast;
    let lens: Vec<Len> = ast
        .all_types()
        .iter()
        .filter_map(|t| match t.kind {
            TypeKind::Array { len, .. } => Some(len),
            _ => None,
        })
        .collect();
    assert!(matches!(lens[..], [Len::Param(n)] if ast.name(n) == "N"));
    assert!(ast.all_types().iter().any(|t| t.kind == TypeKind::Size(8)));
    let mut given: Vec<(String, usize)> = ast
        .all_path_args()
        .map(|(e, args)| match ast.expr(e).kind {
            ExprKind::Path(p) => (ast.name(ast.list(p)[0]).to_string(), args.len()),
            _ => panic!("not a path"),
        })
        .collect();
    given.sort();
    assert_eq!(given, [("qft".to_string(), 1), ("swap".to_string(), 1)]);
    // `const` and `where` are still names elsewhere.
    assert!(
        parse("fn f() { let const = 1\n let where = const }")
            .diagnostics
            .is_empty()
    );
}

#[test]
fn borrow_annotations() {
    let src = "
        fn pick(a: ref String, b: ref String) -> ref[a, b] String { a }
        fn slice(a: ref [Qubit; 4]) -> ref[a] [Qubit; 4] { a }
        fn plain(a: ref [Qubit; 4]) -> ref [Qubit; 4] { a }
        fn win(q: ref Qubit) -> Window[q] { Window { q } }
        fn pair<T>(a: ref T, b: ref T) -> PairRef<T>[a, b] { PairRef { a, b } }
        struct S {
            state: Qubit,
            fn get(mut self) -> mut[self.state] Qubit { mut self.state }
        }
    ";
    let parsed = parse(src);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ast = &parsed.ast;
    let fns = ast.all_fns();
    // pick: ref[a, b] String
    let TypeKind::Ref {
        mutable: false,
        borrows,
        ..
    } = ast.ty(fns[0].ret.unwrap()).kind
    else {
        panic!("expected ref[a, b]");
    };
    let names: Vec<&str> = ast.list(borrows).iter().map(|p| ast.name(p.root)).collect();
    assert_eq!(names, ["a", "b"]);
    // slice: ref[a] [Qubit; 4]
    let TypeKind::Ref { borrows, inner, .. } = ast.ty(fns[1].ret.unwrap()).kind else {
        panic!("expected ref[a] [Qubit; 4]");
    };
    assert_eq!(ast.list(borrows).len(), 1);
    assert!(matches!(ast.ty(inner).kind, TypeKind::Array { .. }));
    // plain: ref [Qubit; 4] (array, not a borrow list)
    let TypeKind::Ref { borrows, inner, .. } = ast.ty(fns[2].ret.unwrap()).kind else {
        panic!("expected ref [Qubit; 4]");
    };
    assert!(borrows.is_empty());
    assert!(matches!(ast.ty(inner).kind, TypeKind::Array { .. }));
    // win: Window[q]
    let TypeKind::Borrowed { inner, borrows } = ast.ty(fns[3].ret.unwrap()).kind else {
        panic!("expected Window[q]");
    };
    assert!(matches!(ast.ty(inner).kind, TypeKind::Path(_)));
    assert_eq!(ast.name(ast.list(borrows)[0].root), "q");
    // pair: PairRef<T>[a, b]
    let TypeKind::Borrowed { inner, borrows } = ast.ty(fns[4].ret.unwrap()).kind else {
        panic!("expected PairRef<T>[a, b]");
    };
    assert!(matches!(ast.ty(inner).kind, TypeKind::Generic { .. }));
    assert_eq!(ast.list(borrows).len(), 2);
    // get: mut[self.state] Qubit
    let TypeKind::Ref {
        mutable: true,
        borrows,
        ..
    } = ast.ty(fns[5].ret.unwrap()).kind
    else {
        panic!("expected mut[self.state]");
    };
    let place = ast.list(borrows)[0];
    assert_eq!(ast.name(place.root), "self");
    let fields: Vec<&str> = ast
        .list(place.fields)
        .iter()
        .map(|&s| ast.name(s))
        .collect();
    assert_eq!(fields, ["state"]);
}

#[test]
fn negative_ctrl_controls() {
    assert_eq!(expr("ctrl !a { b.x() }"), "(ctrl !a)");
    assert_eq!(
        expr("ctrl !a, b, !r[0] { c.x() }"),
        "(ctrl !a b !(index r 0))"
    );
}

#[test]
fn adj_block() {
    assert_eq!(expr("adj { q.h(); q.s() }"), "(adj (block))");
}

#[test]
fn inclusive_range_for() {
    assert_eq!(expr("for i in 0..=3 { i }"), "(for= i 0 3)");
}

#[test]
fn loop_expression() {
    assert_eq!(expr("loop { break 42 }"), "(loop)");
}

#[test]
fn const_item() {
    let parsed = parse("pub const N: Int = 4\nconst PI2: Float = 6.28\n");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    assert_eq!(parsed.ast.all_items().len(), 2);
}

#[test]
fn try_operator() {
    assert_eq!(expr("a.parse_int()?"), "(? (method a parse_int ))");
    assert_eq!(expr("mv opt?"), "(? (mv opt))");
}

#[test]
fn match_guards_and_or_patterns() {
    assert_eq!(
        expr("match x { 0 | 1 => 1, n if n > 2 => n, _ => 0 }"),
        "(match x ((or 0 1) 1) (n n) (_ 0))"
    );
}

#[test]
fn where_clauses_and_where_blocks_in_structs_and_enums() {
    let parsed = parse(
        "struct Matrix<const R: Int, const C: Int> {\n\
             data: [[Int; C]; R]\n\
             where: Int\n\
             where R == C {\n\
                 pub fn trace(ref self) -> Int { 0 }\n\
                 where R == 2 {\n\
                     fn det2(ref self) -> Int { 0 }\n\
                 }\n\
             }\n\
             fn det(ref self) -> Int where R == 2, C == 2 { 0 }\n\
         }\n\
         enum Box<T> {\n\
             Some(T)\n\
             where T == Qubit {\n\
                 fn flip(mut self) {}\n\
             }\n\
         }\n",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ast = &parsed.ast;
    let items: Vec<&Item> = ast.list(ast.root).iter().map(|&i| ast.item(i)).collect();
    let ItemKind::Struct { fields, methods, .. } = items[0].kind else {
        panic!("expected struct");
    };
    assert_eq!(ast.list(fields).len(), 2); // `data` and contextual `where`
    let methods = ast.list(methods);
    assert_eq!(methods.len(), 3);
    assert_eq!(ast.list(ast.function(methods[0]).generics.wheres).len(), 1);
    assert_eq!(ast.list(ast.function(methods[1]).generics.wheres).len(), 2); // R == C + R == 2
    assert_eq!(ast.list(ast.function(methods[2]).generics.wheres).len(), 2); // R == 2, C == 2
    let ItemKind::Enum { methods: emethods, .. } = items[1].kind else {
        panic!("expected enum");
    };
    assert_eq!(ast.list(emethods).len(), 1);
    assert_eq!(ast.list(ast.function(ast.list(emethods)[0]).generics.wheres).len(), 1);
}

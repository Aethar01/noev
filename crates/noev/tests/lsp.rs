//! Talks to `noev lsp` as an editor would, over its standard input and output.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl Client {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_noev"))
            .arg("lsp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("noev lsp starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Client {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let init = client.request(
            "initialize",
            json!({ "capabilities": { "general": { "positionEncodings": ["utf-16"] } } }),
        );
        assert_eq!(init["capabilities"]["hoverProvider"], json!(true));
        client.notify("initialized", json!({}));
        client
    }

    fn send(&mut self, message: Value) {
        let body = message.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn receive(&mut self) -> Value {
        let mut length = 0;
        loop {
            let mut line = String::new();
            self.stdout.read_line(&mut line).unwrap();
            let line = line.trim();
            if line.is_empty() {
                break;
            }
            if let Some(n) = line.strip_prefix("Content-Length: ") {
                length = n.parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        self.stdout.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Sends a request and returns its result, skipping notifications that come first.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let message = self.receive();
            if message["id"] == json!(id) {
                return message["result"].clone();
            }
        }
    }

    /// The next diagnostics published.
    fn diagnostics(&mut self) -> Vec<Value> {
        loop {
            let message = self.receive();
            if message["method"] == "textDocument/publishDiagnostics" {
                return message["params"]["diagnostics"].as_array().unwrap().clone();
            }
        }
    }

    fn open(&mut self, uri: &str, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri, "languageId": "noev", "version": 1, "text": text } }),
        );
    }

    fn at(&mut self, method: &str, uri: &str, line: u32, character: u32) -> Value {
        self.request(
            method,
            json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character } }),
        )
    }

    fn stop(mut self) {
        self.request("shutdown", Value::Null);
        self.notify("exit", Value::Null);
        assert!(self.child.wait().unwrap().success());
    }
}

const PROGRAM: &str = "struct Experiment {
    angle: Float
    state: Qubit

    fn finish(mv self) -> Bit {
        mv self.state.measure()
    }
}

fn bell() -> (Bit, Bit) {
    let a = |+>
    let b = |0>
    ctrl a { b.x() }
    (mv a.measure(), mv b.measure())
}

fn main() {
    let e = Experiment { angle: 0.5, state: |0> }
    print(e.angle, mv e.finish())
    let d = sample 10 { bell() }
    print(d)
}
";

#[test]
fn diagnostics_follow_the_text() {
    let mut client = Client::start();
    let uri = "file:///tmp/bad.nv";
    client.open(uri, "fn main() {\n    let q = |+>\n}\n");
    let diagnostics = client.diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0]["code"], "N003");
    assert_eq!(diagnostics[0]["range"]["start"]["line"], 2);

    // Fixing it clears the error.
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{ "text": "fn main() {\n    let q = |+>\n    mv q.discard()\n}\n" }],
        }),
    );
    assert!(client.diagnostics().is_empty());
    client.stop();
}

#[test]
fn hover_definition_and_symbols() {
    let mut client = Client::start();
    let uri = "file:///tmp/program.nv";
    client.open(uri, PROGRAM);
    assert!(client.diagnostics().is_empty());

    // Hover over `bell` where it is called: its signature.
    let hover = client.at("textDocument/hover", uri, 19, 25);
    let text = hover["contents"]["value"].as_str().unwrap();
    assert!(text.contains("fn bell() -> (Bit, Bit)"), "{text}");

    // Hover over a variable: its type.
    let hover = client.at("textDocument/hover", uri, 20, 10);
    let text = hover["contents"]["value"].as_str().unwrap();
    assert!(text.contains("d: Distribution<(Bit, Bit)>"), "{text}");

    // Go to the definition of the method `finish`, and of the field `angle`.
    let def = client.at("textDocument/definition", uri, 18, 25);
    assert_eq!(
        def["range"]["start"],
        json!({ "line": 4, "character": 7 }),
        "{def}"
    );
    let def = client.at("textDocument/definition", uri, 18, 13);
    assert_eq!(def["range"]["start"]["line"], 1, "{def}");

    let symbols = client.request(
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": uri } }),
    );
    let names: Vec<&str> = symbols
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Experiment", "bell", "main"]);
    client.stop();
}

#[test]
fn lsp_extended_features() {
    let mut client = Client::start();
    let uri = "file:///tmp/extended.nv";
    let src = "fn flip(q: mut Qubit) {\n    q.x()\n}\n\nfn main() {\n    let a = |0>\n    flip(a)\n    let b = mv a.measure()\n    print(b)\n}\n";
    client.open(uri, src);
    assert!(client.diagnostics().is_empty());

    // 1. Completions on Qubit after `.`
    let comp = client.at("textDocument/completion", uri, 1, 6);
    let labels: Vec<&str> = comp
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["label"].as_str())
        .collect();
    assert!(
        labels.contains(&"h") && labels.contains(&"measure_reset"),
        "{labels:?}"
    );

    // 2. Signature help inside `flip(a)`
    let sig = client.at("textDocument/signatureHelp", uri, 6, 9);
    let sig_label = sig["signatures"][0]["label"].as_str().unwrap();
    assert!(sig_label.contains("fn flip(q: mut Qubit)"), "{sig_label}");

    // 3. References & rename of `flip`
    let refs = client.request(
        "textDocument/references",
        json!({
            "textDocument": { "uri": uri },
            "position": { "line": 0, "character": 4 },
            "context": { "includeDeclaration": true }
        }),
    );
    assert_eq!(refs.as_array().unwrap().len(), 2, "{refs}");
    let renamed = client.request(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": uri },
            "position": { "line": 0, "character": 4 },
            "newName": "toggle"
        }),
    );
    assert_eq!(renamed["changes"][uri].as_array().unwrap().len(), 2);

    // 4. Inlay hints (inferred `: Bit`, implicit `mut `, inferred `rev `)
    let hints = client.request(
        "textDocument/inlayHint",
        json!({
            "textDocument": { "uri": uri },
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 10, "character": 0 } }
        }),
    );
    let hint_labels: Vec<&str> = hints
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["label"].as_str())
        .collect();
    assert!(hint_labels.contains(&"rev "), "{hint_labels:?}");
    assert!(hint_labels.contains(&"mut "), "{hint_labels:?}");
    assert!(
        hint_labels.iter().any(|l| l.contains("Bit")),
        "{hint_labels:?}"
    );

    // 5. Semantic tokens & workspace symbols
    let sem = client.request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": uri } }),
    );
    assert!(!sem["data"].as_array().unwrap().is_empty());
    let wsym = client.request("workspace/symbol", json!({ "query": "fli" }));
    assert_eq!(wsym[0]["name"], "flip");

    // 6. Code action quick fix on N003
    let bad_uri = "file:///tmp/bad_action.nv";
    client.open(bad_uri, "fn main() {\n    let q = |0>\n    q.h()\n}\n");
    let diags = client.diagnostics();
    assert_eq!(diags[0]["code"], "N003");
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": bad_uri },
            "range": diags[0]["range"],
            "context": { "diagnostics": diags }
        }),
    );
    let titles: Vec<&str> = actions
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(titles.iter().any(|t| t.contains("Discard")), "{titles:?}");

    // 7. Document formatting
    let fmt_uri = "file:///tmp/messy_lsp.nv";
    client.open(fmt_uri, "fn main(){\nlet x=1+2\nprint(x)\n}\n");
    let _ = client.diagnostics();
    let edits = client.request(
        "textDocument/formatting",
        json!({
            "textDocument": { "uri": fmt_uri },
            "options": { "tabSize": 4, "insertSpaces": true }
        }),
    );
    assert_eq!(
        edits[0]["newText"],
        "fn main() {\n    let x = 1 + 2\n    print(x)\n}\n"
    );

    client.stop();
}

const DOCUMENTED: &str = "/// Flips `q` when `flip` is 1.
fn correct(q: mut Qubit, flip: Bit) {
    if flip == 1 { q.x() }
}

fn bell() -> (Bit, Bit) {
    let a = |+>
    let b = |0>
    ctrl a { b.x() }
    let m = mv a.measure()
    correct(b, m)
    (m, mv b.measure())
}

fn main() {
    let d = sample 10 { bell() }
    print(d.count((0, 0)), Float::PI)
}
";

fn hover_text(client: &mut Client, uri: &str, line: u32, character: u32) -> String {
    let hover = client.at("textDocument/hover", uri, line, character);
    hover["contents"]["value"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[test]
fn hover_explains_functions_builtins_and_keywords() {
    let mut client = Client::start();
    let uri = "file:///tmp/documented.nv";
    client.open(uri, DOCUMENTED);
    assert!(client.diagnostics().is_empty());

    // A function: signature, doc comment, how it runs, whether it is reversible.
    let text = hover_text(&mut client, uri, 10, 5);
    assert!(
        text.contains("fn correct(q: mut Qubit, flip: Bit)"),
        "{text}"
    );
    assert!(text.contains("Flips `q` when `flip` is 1."), "{text}");
    assert!(text.contains("**Runs as** a circuit"), "{text}");
    assert!(text.contains("**Reversible** (inferred)"), "{text}");
    let text = hover_text(&mut client, uri, 5, 4);
    assert!(
        text.contains("**Not reversible**: it creates qubits"),
        "{text}"
    );

    // Built-ins: a gate, measure, a distribution method, a constant.
    assert!(hover_text(&mut client, uri, 8, 16).contains("Pauli X"));
    assert!(hover_text(&mut client, uri, 9, 18).contains("Measures the qubit in the Z basis"));
    assert!(hover_text(&mut client, uri, 16, 13).contains("How many runs gave `x`"));
    assert!(hover_text(&mut client, uri, 16, 33).contains("π = 3.14159"));

    // Keywords and literals.
    assert!(hover_text(&mut client, uri, 8, 4).contains("under quantum control"));
    assert!(hover_text(&mut client, uri, 9, 12).contains("Gives the value away"));
    assert!(hover_text(&mut client, uri, 15, 13).contains("Runs the block `n` times"));
    let text = hover_text(&mut client, uri, 6, 13);
    assert!(
        text.contains("|+>: Qubit") && text.contains("A fresh qubit: |+⟩"),
        "{text}"
    );

    // A variable holding qubits says it must be consumed.
    assert!(hover_text(&mut client, uri, 7, 8).contains("must be consumed exactly once"));
    client.stop();
}

const ENUMS: &str = "/// A measurement basis.
enum Basis {
    X
    Y

    fn flip(ref self) -> Self {
        match self {
            Basis::X => Basis::Y,
            Basis::Y => Basis::X,
        }
    }
}

fn main() {
    print(Basis::X.flip())
}
";

#[test]
fn enums_hover_definition_and_symbols() {
    let mut client = Client::start();
    let uri = "file:///tmp/enums.nv";
    client.open(uri, ENUMS);
    assert!(client.diagnostics().is_empty());

    // The enum, from a type annotation: its variants and methods, and its doc comment.
    let text = hover_text(&mut client, uri, 5, 26);
    assert!(
        text.contains("enum Basis {") && text.contains("fn Basis::flip(ref self) -> Basis"),
        "{text}"
    );
    assert!(text.contains("A measurement basis."), "{text}");
    // A variant in a pattern, and as a value.
    assert!(hover_text(&mut client, uri, 7, 18).contains("Basis::X"));
    assert!(hover_text(&mut client, uri, 7, 31).contains("Basis::Y"));
    assert!(hover_text(&mut client, uri, 6, 9).contains("Runs the first arm"));

    // Go to the variant `Y` from the value `Basis::Y`.
    let def = client.at("textDocument/definition", uri, 7, 31);
    assert_eq!(
        def["range"]["start"],
        json!({ "line": 3, "character": 4 }),
        "{def}"
    );

    let symbols = client.request(
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": uri } }),
    );
    let basis = &symbols[0];
    assert_eq!(basis["name"], "Basis");
    let children: Vec<&str> = basis["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(children, ["X", "Y", "flip"]);
    client.stop();
}

const OPTIONS: &str = "fn first(c: Bool) -> Option<Int> {
    if c { Some(1) } else { None }
}

fn main() {
    print(first(true))
}
";

#[test]
fn option_variants_hover() {
    let mut client = Client::start();
    let uri = "file:///tmp/options.nv";
    client.open(uri, OPTIONS);
    assert!(client.diagnostics().is_empty());

    // `Some` and `None`, with the `Option` they make.
    let text = hover_text(&mut client, uri, 1, 12);
    assert!(text.contains("Some(Int): Option<Int>"), "{text}");
    let text = hover_text(&mut client, uri, 1, 29);
    assert!(
        text.contains("None: Option<Int>") && text.contains("No value"),
        "{text}"
    );
    client.stop();
}

const OUTCOMES: &str = "/// What happened.
enum Outcome {
    /// It worked.
    Success(Bit)
    /// Try again.
    Retry { attempts: Int, last: Bit }
    Failed
}

fn show(o: ref Outcome) -> Int {
    match o {
        Outcome::Success(m) => Int(m),
        Outcome::Retry { attempts, last: l } => attempts + Int(l),
        Outcome::Failed => 0,
    }
}

fn main() {
    let a = Outcome::Success(1)
    let b = Outcome::Retry { attempts: 2, last: 0 }
    print(show(a), show(b))
}
";

#[test]
fn data_variants_hover_and_definition() {
    let mut client = Client::start();
    let uri = "file:///tmp/outcomes.nv";
    client.open(uri, OUTCOMES);
    assert!(client.diagnostics().is_empty());

    // Declarations: a variant, with its doc comment, and a field of one.
    let text = hover_text(&mut client, uri, 3, 4);
    assert!(
        text.contains("Outcome::Success(Bit)") && text.contains("It worked."),
        "{text}"
    );
    let text = hover_text(&mut client, uri, 5, 12);
    assert!(
        text.contains("attempts: Int") && !text.contains("Try again"),
        "{text}"
    );

    // A field in a pattern, and the name it binds.
    assert!(hover_text(&mut client, uri, 12, 35).contains("last: Bit"));
    assert!(hover_text(&mut client, uri, 12, 41).contains("let l: Bit"));
    let def = client.at("textDocument/definition", uri, 12, 35);
    assert_eq!(
        def["range"]["start"],
        json!({ "line": 5, "character": 27 }),
        "{def}"
    );

    // A field in a struct literal, and a variant called with its data.
    assert!(hover_text(&mut client, uri, 19, 42).contains("last: Bit"));
    let def = client.at("textDocument/definition", uri, 18, 21);
    assert_eq!(
        def["range"]["start"],
        json!({ "line": 3, "character": 4 }),
        "{def}"
    );
    client.stop();
}

/// The next diagnostics published, with the URI they are for.
fn next_diagnostics(client: &mut Client) -> (String, Vec<Value>) {
    loop {
        let message = client.receive();
        if message["method"] == "textDocument/publishDiagnostics" {
            let params = &message["params"];
            let diagnostics = params["diagnostics"].as_array().unwrap().clone();
            return (params["uri"].as_str().unwrap().to_string(), diagnostics);
        }
    }
}

#[test]
fn files_of_a_package_are_checked_together() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/packages/vqe/src")
        .canonicalize()
        .unwrap();
    let uri = |file: &str| format!("file://{}", dir.join(file).display());
    let main = uri("main.nv");
    let mut client = Client::start();
    client.open(
        &main,
        &std::fs::read_to_string(dir.join("main.nv")).unwrap(),
    );
    // Its imports, from other modules and a dependency, resolve.
    let (for_uri, diagnostics) = next_diagnostics(&mut client);
    assert_eq!(for_uri, main);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    // `prepare`, on line 8, is defined in `ansatz.nv`.
    let definition = client.at("textDocument/definition", &main, 7, 14);
    assert_eq!(definition["uri"], uri("ansatz.nv"));
    assert_eq!(definition["range"]["start"]["line"], 4);
    let hover = client.at("textDocument/hover", &main, 7, 14);
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("fn prepare(layer: Layer) -> Qubit"),
        "{hover:?}"
    );

    // Making `prepare` private, in the editor, breaks the import in `main.nv`.
    let ansatz = uri("ansatz.nv");
    let text = std::fs::read_to_string(dir.join("ansatz.nv")).unwrap();
    client.open(&ansatz, &text.replace("pub fn prepare", "fn prepare"));
    let mut published = Vec::new();
    for _ in 0..2 {
        published.push(next_diagnostics(&mut client));
    }
    let (_, diagnostics) = published
        .iter()
        .find(|(u, _)| *u == main)
        .expect("main.nv rechecked");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0]["message"], "`prepare` is private");
    assert_eq!(diagnostics[0]["range"]["start"]["line"], 1);
    client.stop();
}

#[test]
fn utf8_completion_and_field_rename_preserve_syntax() {
    let src = "// State |ψ⟩\nstruct Gate {\n    angle: Float\n}\n\nfn main() {\n    let g = Gate { angle: 1.0 }\n    let x = g.angle\n    print(x)\n}\n";
    let mut client = Client::start();
    let uri = "file:///tmp/utf8_rename.nv";
    client.open(uri, src);
    assert!(client.diagnostics().is_empty());

    // Completion directly after a non-ASCII UTF-8 character (`⟩`) must not panic.
    let comp = client.at("textDocument/completion", uri, 0, 12);
    assert!(comp.is_array(), "{comp}");

    // Renaming struct field `angle` must only replace the identifier, preserving `: Float`.
    let rename = client.request(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": uri },
            "position": { "line": 2, "character": 5 },
            "newName": "theta"
        }),
    );
    let edits = rename["changes"][uri].as_array().expect("rename edits");
    assert!(!edits.is_empty(), "{rename}");
    let decl_edit = edits
        .iter()
        .find(|e| e["range"]["start"]["line"] == 2)
        .expect("field declaration edit");
    assert_eq!(decl_edit["range"]["start"]["character"], 4, "{decl_edit}");
    assert_eq!(decl_edit["range"]["end"]["character"], 9, "{decl_edit}");

    // Invalid identifier for rename (keyword) returns null.
    let bad_rename = client.request(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": uri },
            "position": { "line": 2, "character": 5 },
            "newName": "fn"
        }),
    );
    assert!(bad_rename.is_null(), "{bad_rename}");
    client.stop();
}

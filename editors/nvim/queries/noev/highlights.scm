; Highlighting for Noev, with Neovim's capture names.

; Names, most general first: later patterns win.

(identifier) @variable

(parameter
  name: (identifier) @variable.parameter)

((identifier) @constant
  (#match? @constant "^[A-Z][A-Z0-9_]*$"))

(type_identifier) @type

((type_identifier) @type.builtin
  (#any-of? @type.builtin
    "Int" "Float" "Complex" "Bool" "Bit" "String" "Qubit" "Observable" "Distribution" "Basis"
    "Option" "Result" "Vec"
    "i8" "i16" "i32" "i64" "u8" "u16" "u32" "u64" "f32" "f64" "c32" "c64"))


(self) @variable.builtin

(field_identifier) @variable.member

(field_expression
  field: (integer) @variable.member)

(place_field
  field: (integer) @variable.member)

; Paths: `Float::PI`, `Experiment::new`.
(path
  (identifier) @type
  (#match? @type "^[A-Z]"))

; The last part of a path, when capitalised, is a variant or a constant: `Basis::X`.
(path
  (identifier) @constant .
  (#match? @constant "^[A-Z]"))

(constant) @constant

; Functions

(function_item
  name: (identifier) @function)

(function_signature_item
  name: (identifier) @function)

(call_expression
  function: (identifier) @function.call)

(call_expression
  function: (path
    (identifier) @function.call .))

; Conversions and observables look like calls to types: `Float(n)`, `Z(0)`.
(call_expression
  function: (identifier) @type.builtin
  (#any-of? @type.builtin "Int" "Float" "Complex" "Bool" "Bit"))

(call_expression
  function: (identifier) @function.builtin
  (#any-of? @function.builtin "X" "Y" "Z" "I" "P" "PX" "print" "eprint" "measure" "measure_reset" "measure_in" "swap" "qasm"))

(method_identifier) @function.method.call

; Quantum literals

(ket) @string.special

(bra) @string.special

; Literals

(integer) @number

(float) @number.float

(imaginary) @number.float

(boolean) @boolean

(string) @string

(escape_sequence) @string.escape

(interpolation
  "{" @punctuation.special
  "}" @punctuation.special)

(format_spec) @string.special

(line_comment) @comment

((line_comment) @comment.documentation
  (#match? @comment.documentation "^///"))

(block_comment) @comment

; Keywords

[
  "let"
  "enum"
  "struct"
  "trait"
  "impl"
  "type"
  "extern"
  "assert"
] @keyword

"fn" @keyword.function

"use" @keyword.import

[
  "where"
  "const"
] @keyword

(type_parameter
  name: (type_identifier) @type)

"as" @keyword.operator

(visibility_modifier) @keyword.modifier

[
  "if"
  "else"
  "match"
] @keyword.conditional

[
  "while"
  "loop"
  "for"
  "in"
] @keyword.repeat

[
  "return"
  "break"
  (continue_statement)
] @keyword.return

[
  "and"
  "or"
  "not"
] @keyword.operator

; Ownership, and the quantum words.
(ownership) @keyword.modifier

(mutable) @keyword.modifier

(reference_type
  [
    "ref"
    "mut"
  ] @keyword.modifier)

(modifier) @keyword.modifier

(test_modifier
  [
    "test"
    "fail"
  ] @attribute)

[
  "sample"
  "ctrl"
  "adj"
  "within"
  "with"
  "do"
  "unsafe"
] @keyword

; Operators and punctuation

[
  "+"
  "-"
  "*"
  "/"
  "%"
  "&"
  "|"
  "^"
  "~"
  "<<"
  ">>"
  "=="
  "!="
  "!"
  "<"
  "<="
  ">"
  ">="
  "="
  "+="
  "-="
  "*="
  "/="
  "%="
  "&="
  "|="
  "^="
  "<<="
  ">>="
  "->"
  "=>"
  ".."
  "..="
  "?"
] @operator

[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

[
  ","
  ";"
  ":"
  "::"
  "."
] @punctuation.delimiter

(wildcard) @character.special

(rest_pattern) @character.special

; The variants of `Option` and `Result`, named alone; last, so they win over calls.
((identifier) @constant.builtin
  (#any-of? @constant.builtin "Some" "None" "Ok" "Err"))

; Sized number types called as conversions; last, so they win over calls: `u8(x)`, `u8::try_from(x)`.
((identifier) @type.builtin
  (#any-of? @type.builtin
    "i8" "i16" "i32" "i64" "u8" "u16" "u32" "u64" "f32" "f64" "c32" "c64"))

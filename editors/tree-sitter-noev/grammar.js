/**
 * @file Tree-sitter grammar for Noev (spec/grammar.md), for editors: highlighting, folding,
 * indentation and text objects. The compiler's own parser is the authority; this grammar
 * accepts the same programs, but treats line breaks as whitespace.
 */

/* eslint-disable no-undef */

const PREC = {
  or: 1,
  and: 2,
  not: 3,
  compare: 4,
  bitor: 5,
  bitxor: 6,
  bitand: 7,
  shift: 8,
  add: 9,
  mul: 10,
  unary: 11,
  postfix: 12,
  path: 13,
};

const sepBy = (sep, rule) => optional(seq(rule, repeat(seq(sep, rule)), optional(sep)));

module.exports = grammar({
  name: 'noev',

  extras: ($) => [/\s/, $.line_comment, $.block_comment],

  // A `<`, `-` or `[` starting a line (src/scanner.c).
  externals: ($) => [$._line_start_angle, $._line_start_minus, $._line_start_lbracket],

  word: ($) => $.identifier,

  // `if ready { … }`: `ready { … }` could start a struct literal; the parser keeps both
  // readings until one fails.
  conflicts: ($) => [
    [$._primary, $.struct_expression],
    [$._contextual_name, $.ownership],
    [$._contextual_name, $.closure_expression],
    // `<s| x`: a measurement test, unless a ket follows and makes it an expectation value.
    [$.measurement_test, $._observable],
    // `<bell()| x`: the same, with a preparation in the bra.
    [$.preparation_test, $._observable],
    // `<0|bell()>`: an amplitude, unless the `>` compares a measurement test.
    [$._postfix, $.amplitude],
    [$._contextual_name, $.with_expression],
    [$._contextual_name, $.ctrl_expression],
  ],

  rules: {
    source_file: ($) => repeat($._item),

    _item: ($) =>
      choice(
        $.struct_item,
        $.enum_item,
        $.type_item,
        $.const_item,
        $.function_item,
        $.trait_item,
        $.impl_item,
        $.extern_item,
        $.use_declaration,
      ),

    // Items

    // `pub`, `pub(pkg)`, `pub(super)`, `pub(self)`, `pub(in a::b)` (spec/modules.md §4).
    visibility_modifier: ($) =>
      seq(
        'pub',
        optional(seq('(', choice('pkg', 'super', 'self', seq('in', $._use_path)), ')')),
      ),

    // Paths in `use` and `pub(in …)`, left-recursive so that after `a::` one token decides
    // between a name, `*` and `{`.
    _use_path: ($) => choice($.identifier, $.scoped_path),

    scoped_path: ($) =>
      seq(field('path', $._use_path), '::', field('name', $.identifier)),

    // `use a::b as c`, `use a::*`, `use a::{self, b, c::*}`.
    use_declaration: ($) => seq(optional($.visibility_modifier), 'use', $._use_tree),

    _use_tree: ($) => choice($._use_path, $.use_as_clause, $.use_wildcard, $.use_list),

    use_as_clause: ($) =>
      seq(field('path', choice($._use_path, $.self)), 'as', field('alias', $.identifier)),

    use_wildcard: ($) => seq($._use_path, '::', '*'),

    use_list: ($) =>
      seq(
        optional(seq($._use_path, '::')),
        '{',
        sepBy(',', choice($._use_tree, $.self)),
        '}',
      ),

    // `<T: Copy + Measure<Result = Bit>, const N: Int>` (spec/types.md §6).
    type_parameters: ($) =>
      seq('<', sepBy(',', choice($.type_parameter, $.size_parameter)), '>'),

    type_parameter: ($) =>
      seq(
        field('name', alias($.identifier, $.type_identifier)),
        optional(seq(':', $.bounds)),
        optional(seq('=', field('default', $._type))),
      ),

    size_parameter: ($) =>
      seq(
        'const',
        field('name', $.identifier),
        ':',
        field('type', $._type),
        optional(seq('=', field('default', $._type_argument))),
      ),

    bounds: ($) => prec.right(seq($.bound, repeat(seq('+', $.bound)))),

    bound: ($) =>
      seq(
        field('trait', choice(alias($.identifier, $.type_identifier), $.scoped_path)),
        optional(
          choice(
            seq('<', sepBy(',', choice($._type_argument, $.associated_binding)), '>'),
            seq('(', sepBy(',', $._type), ')', optional(seq('->', $._type))),
          ),
        ),
      ),

    associated_binding: ($) =>
      seq(field('name', alias($.identifier, $.type_identifier)), '=', field('type', $._type)),

    where_clause: ($) =>
      seq('where', $.where_predicate, repeat(seq(',', $.where_predicate)), optional(',')),

    where_predicate: ($) =>
      choice(
        seq(field('name', alias($.identifier, $.type_identifier)), ':', $.bounds),
        seq(
          field('name', alias($.identifier, $.type_identifier)),
          '==',
          field('value', choice($._type_argument, $.where_size_expression)),
        ),
      ),

    where_size_expression: ($) =>
      prec.left(
        seq(
          choice($.integer, $.identifier, $.where_size_expression),
          choice('+', '-', '*', '/', '%', '<<', '>>'),
          choice($.integer, $.identifier, $.where_size_expression),
        ),
      ),

    where_block: ($) =>
      seq($.where_clause, '{', repeat(choice($.function_item, $.where_block, ',')), '}'),

    _type_argument: ($) => choice($._type, $.integer, $.size_expression),
    // `Reg<{N + 1}>`: a size computed from size parameters.
    size_expression: ($) => seq('{', $._expression, '}'),

    // `type Byte = [Bit; 8]`.
    type_item: ($) =>
      seq(
        optional($.visibility_modifier),
        'type',
        field('name', alias($.identifier, $.type_identifier)),
        '=',
        field('type', $._type),
      ),

    const_item: ($) =>
      seq(
        optional($.visibility_modifier),
        'const',
        field('name', $.identifier),
        ':',
        field('type', $._type),
        '=',
        field('value', $._expression),
      ),

    struct_item: ($) =>
      seq(
        optional($.visibility_modifier),
        'struct',
        field('name', alias($.identifier, $.type_identifier)),
        optional(field('type_parameters', $.type_parameters)),
        '{',
        repeat(choice($.field_declaration, $.function_item, $.where_block, ',')),
        '}',
      ),

    enum_item: ($) =>
      seq(
        optional($.visibility_modifier),
        'enum',
        field('name', alias($.identifier, $.type_identifier)),
        optional(field('type_parameters', $.type_parameters)),
        '{',
        repeat(choice($.enum_variant, $.function_item, $.where_block, ',')),
        '}',
      ),

    enum_variant: ($) =>
      seq(
        field('name', alias($.identifier, $.constant)),
        optional(
          choice(
            seq('(', sepBy(',', $._type), ')'),
            seq('{', repeat(choice($.field_declaration, ',')), '}'),
          ),
        ),
      ),

    field_declaration: ($) =>
      seq(
        optional($.visibility_modifier),
        field('name', alias($.identifier, $.field_identifier)),
        ':',
        field('type', $._type),
      ),

    function_item: ($) => seq($._function_signature, field('body', $.block)),

    test_modifier: ($) =>
      seq('test', optional(seq('(', 'fail', optional(seq('=', $.string)), ')'))),

    _function_signature: ($) =>
      seq(
        optional($.visibility_modifier),
        optional($.test_modifier),
        optional(alias('unsafe', $.modifier)),
        optional(alias('rev', $.modifier)),
        optional(alias('circuit', $.modifier)),
        'fn',
        field('name', $.identifier),
        optional(field('type_parameters', $.type_parameters)),
        field('parameters', $.parameters),
        optional(seq('->', field('return_type', $._type))),
        optional($.where_clause),
        optional($.rev_clauses),
      ),

    rev_clauses: ($) =>
      seq(
        $.rev_clause,
        repeat(seq(optional(','), $.rev_clause)),
      ),

    rev_clause: ($) =>
      seq(
        field('kind', choice('adj', 'ctrl')),
        '=',
        field('target', $.identifier),
      ),

    function_signature_item: ($) => $._function_signature,

    parameters: ($) => seq('(', sepBy(',', choice($.self_parameter, $.parameter)), ')'),

    self_parameter: ($) => seq($.ownership, $.self),

    parameter: ($) => seq(field('name', $.identifier), ':', field('type', $._type)),

    trait_item: ($) =>
      seq(
        optional($.visibility_modifier),
        'trait',
        field('name', alias($.identifier, $.type_identifier)),
        optional(field('type_parameters', $.type_parameters)),
        '{',
        repeat(
          choice(
            $.function_item,
            $.function_signature_item,
            seq('type', $.identifier, optional(seq(':', $.bounds))),
            ';',
          ),
        ),
        '}',
      ),

    impl_item: ($) =>
      seq(
        'impl',
        optional(field('type_parameters', $.type_parameters)),
        field('trait', $.bound),
        'for',
        field('type', $._type),
        optional($.where_clause),
        '{',
        repeat(choice($.function_item, seq('type', $.identifier, '=', $._type), ';')),
        '}',
      ),

    extern_item: ($) =>
      seq(
        optional($.visibility_modifier),
        'extern',
        choice(
          $.function_signature_item,
          seq($.string, '{', repeat(choice($.function_signature_item, ';')), '}'),
          seq($.string, $.struct_item),
          seq($.string, $.function_item),
        ),
      ),

    // Types

    _type: ($) =>
      choice(
        $.type_path,
        $.generic_type,
        $.reference_type,
        $.impl_trait_type,
        $.extern_fn_type,
        $.unit_type,
        $.tuple_type,
        $.array_type,
      ),

    impl_trait_type: ($) => prec.right(seq('impl', $.bounds)),

    borrow_list: ($) => seq('[', sepBy(',', $._borrow_place), ']'),

    _borrow_place: ($) => seq(choice($.identifier, $.self), repeat(seq('.', $.identifier))),

    type_path: ($) =>
      prec.right(
        seq(
          choice(alias($.identifier, $.type_identifier), alias('Self', $.type_identifier)),
          repeat(seq('::', alias($.identifier, $.type_identifier))),
          optional($.borrow_list),
        ),
      ),

    generic_type: ($) =>
      seq(
        $.type_path,
        '<',
        sepBy(',', $._type_argument),
        '>',
        optional($.borrow_list),
      ),

    reference_type: ($) => prec.right(seq(choice('ref', 'mut'), optional($.borrow_list), $._type)),

    extern_fn_type: ($) =>
      seq(
        'extern',
        $.string,
        'fn',
        '(',
        sepBy(',', $._type),
        ')',
        optional(seq('->', $._type)),
      ),

    unit_type: (_) => seq('(', ')'),

    tuple_type: ($) => seq('(', $._type, ',', sepBy(',', $._type), ')'),

    // The length: a number, a size parameter, or a sum of them (`N + 1`).
    array_type: ($) => seq('[', $._type, ';', $._expression, ']'),

    // Statements

    block: ($) => seq('{', repeat(choice($._statement, ';')), '}'),

    _statement: ($) =>
      choice(
        $.let_declaration,
        $.assignment,
        $.return_statement,
        $.break_statement,
        $.continue_statement,
        $.assert_statement,
        $._expression,
      ),

    let_declaration: ($) =>
      seq(
        'let',
        optional(alias('mut', $.mutable)),
        field('pattern', $._pattern),
        optional(seq(':', field('type', $._type))),
        '=',
        field('value', $._expression),
      ),

    assignment: ($) =>
      prec.right(
        seq(
          field('left', $._expression),
          field('operator', choice('=', '+=', '-=', '*=', '/=', '%=', '&=', '|=', '^=', '<<=', '>>=')),
          field('right', $._expression),
        ),
      ),

    return_statement: ($) => prec.right(seq('return', optional($._expression))),

    break_statement: ($) => prec.right(seq('break', optional($._expression))),

    continue_statement: (_) => 'continue',

    assert_statement: ($) => seq('assert', $._expression, optional(seq(',', $._expression))),

    _pattern: ($) => choice($.or_pattern, $._single_pattern),

    or_pattern: ($) => prec.left(seq($._pattern, '|', $._single_pattern)),

    _single_pattern: ($) =>
      choice(
        $.identifier,
        $._contextual_name,
        $.wildcard,
        $.tuple_pattern,
        $.array_pattern,
        $.variant_pattern,
        $.literal_pattern,
      ),

    // `Basis::X`, `Some(q)`, `None`, `Outcome::Retry { attempts, .. }`. A plain name is a
    // variable, except `None`.
    variant_pattern: ($) =>
      choice(
        seq($.path, optional(choice($._tuple_data_pattern, $._fields_data_pattern))),
        seq(alias($.identifier, $.constant), $._tuple_data_pattern),
        alias('None', $.constant),
      ),

    _tuple_data_pattern: ($) => seq('(', sepBy(',', $._pattern), ')'),

    _fields_data_pattern: ($) =>
      seq('{', sepBy(',', choice($.field_pattern, alias('..', $.rest_pattern))), '}'),

    field_pattern: ($) =>
      seq(field('field', alias($.identifier, $.field_identifier)), optional(seq(':', $._pattern))),

    literal_pattern: ($) =>
      choice(
        $.integer,
        seq(choice('-', alias($._line_start_minus, '-')), $.integer),
        $.boolean,
        $.string,
      ),

    // Contextual keywords are ordinary names everywhere else (`let adj = …`).
    _contextual_name: ($) =>
      alias(choice('mv', 'rev', 'circuit', 'adj', 'ctrl', 'with', 'do', 'within', 'test'), $.identifier),

    wildcard: (_) => '_',

    tuple_pattern: ($) => seq('(', sepBy(',', $._pattern), ')'),

    array_pattern: ($) => seq('[', sepBy(',', $._pattern), ']'),

    // Expressions

    _expression: ($) =>
      choice(
        $.binary_expression,
        $.not_expression,
        $._unary_like,
      ),

    _unary_like: ($) =>
      choice(
        $.closure_expression,
        $.unary_expression,
        $.ownership_expression,
        $.adj_expression,
        $.measurement_test,
        $.preparation_test,
        $._postfix,
      ),

    closure_expression: ($) =>
      prec.right(
        seq(
          optional(alias('mv', $.ownership)),
          choice('||', seq('|', sepBy(',', $.closure_parameter), '|')),
          choice(
            seq('->', field('return_type', $._type), field('body', $.block)),
            field('body', $._expression),
          ),
        ),
      ),

    closure_parameter: ($) =>
      seq(field('name', $.identifier), optional(seq(':', field('type', $._type)))),

    binary_expression: ($) => {
      const table = [
        [PREC.or, 'or'],
        [PREC.and, 'and'],
        [PREC.compare, choice('==', '!=', '<', '<=', '>', '>=')],
        [PREC.bitor, '|'],
        [PREC.bitxor, '^'],
        [PREC.bitand, '&'],
        [PREC.shift, choice('<<', '>>')],
        [PREC.add, choice('+', '-')],
        [PREC.mul, choice('*', '/', '%')],
      ];
      return choice(
        ...table.map(([p, op]) =>
          prec.left(
            p,
            seq(field('left', $._expression), field('operator', op), field('right', $._expression)),
          ),
        ),
      );
    },

    not_expression: ($) => prec(PREC.not, seq('not', $._expression)),

    unary_expression: ($) =>
      prec(PREC.unary, seq(choice('-', alias($._line_start_minus, '-'), '~'), $._expression)),

    ownership: (_) => choice('mv', 'ref', 'mut'),

    ownership_expression: ($) => prec.dynamic(1, prec(PREC.unary, seq($.ownership, $._postfix))),

    adj_expression: ($) => prec.dynamic(1, prec(PREC.unary, seq('adj', choice($.block, $._postfix)))),

    // The operand is unary, so `<1| mv q and ok` is `(<1| mv q) and ok`.
    measurement_test: ($) => seq($.bra, $._unary_like),

    // `<bell()| mv pair`: a measurement test against the state a preparation makes.
    preparation_test: ($) =>
      seq(
        choice('<', $._line_start_angle),
        field('preparation', $._postfix),
        '|',
        $._unary_like,
      ),

    _postfix: ($) =>
      choice(
        $.field_expression,
        $.index_expression,
        $.call_expression,
        $.method_call_expression,
        $.try_expression,
        $._primary,
      ),

    try_expression: ($) => prec(PREC.postfix, seq(field('value', $._postfix), '?')),

    field_expression: ($) =>
      prec(
        PREC.postfix,
        seq(
          field('value', $._postfix),
          '.',
          field('field', choice(alias($.identifier, $.field_identifier), $.integer)),
        ),
      ),

    index_expression: ($) =>
      prec(PREC.postfix, seq(field('value', $._postfix), '[', field('index', $._expression), ']')),

    call_expression: ($) =>
      prec(PREC.postfix, seq(field('function', $._postfix), field('arguments', $.arguments))),

    method_call_expression: ($) =>
      prec(
        PREC.postfix + 1,
        seq(
          field('receiver', $._postfix),
          '.',
          field('method', alias($.identifier, $.method_identifier)),
          field('arguments', $.arguments),
        ),
      ),

    arguments: ($) => seq('(', sepBy(',', $._expression), ')'),

    _primary: ($) =>
      choice(
        $.integer,
        $.float,
        $.imaginary,
        $.boolean,
        $.string,
        $.ket,
        $.identifier,
        $._contextual_name,
        $.path,
        $.generic_function,
        $.self,
        $.struct_expression,
        $.parenthesized_expression,
        $.unit,
        $.tuple_expression,
        $.array_expression,
        $.array_repeat_expression,
        $.expectation,
        $.bra_expectation,
        $.amplitude,
        $.if_expression,
        $.while_expression,
        $.loop_expression,
        $.for_expression,
        $.sample_expression,
        $.match_expression,
        $.ctrl_expression,
        $.with_expression,
        $.unsafe_block,
        $.block,
      ),

    // `swap::<Int>` or `Vec::<Int>::new`: a function or type given its type arguments.
    generic_function: ($) =>
      prec.right(
        seq(
          field('function', choice($.identifier, $.path)),
          // One token, so that after `a::b` the next `::` needs no second token to decide.
          '::<',
          sepBy(',', $._type_argument),
          '>',
          repeat(seq('::', $.identifier)),
        ),
      ),

    path: ($) =>
      prec.right(
        PREC.path,
        seq(
          choice($.identifier, alias('Self', $.type_identifier)),
          repeat1(seq('::', $.identifier)),
        ),
      ),

    struct_expression: ($) =>
      seq(
        field('name', choice(alias($.identifier, $.type_identifier), $.path)),
        '{',
        sepBy(',', $.field_initializer),
        '}',
      ),

    field_initializer: ($) =>
      seq(field('field', alias($.identifier, $.field_identifier)), optional(seq(':', $._expression))),

    parenthesized_expression: ($) => seq('(', $._expression, ')'),

    unit: (_) => seq('(', ')'),

    tuple_expression: ($) => seq('(', $._expression, ',', sepBy(',', $._expression), ')'),

    array_expression: ($) =>
      seq(choice('[', alias($._line_start_lbracket, '[')), sepBy(',', $._expression), ']'),

    array_repeat_expression: ($) =>
      seq(
        choice('[', alias($._line_start_lbracket, '[')),
        $._expression,
        ';',
        $._expression,
        ']',
      ),

    // `<ψ| H |ψ>`, and `<+| H |+>` with a bra and a ket. Preferred to a preparation test
    // followed by `|`, as a bra is.
    expectation: ($) =>
      prec.dynamic(
        1,
        prec.right(
          seq(
            choice('<', $._line_start_angle),
            field('preparation', $._postfix),
            '|',
            field('observable', $._observable),
            '|',
            $._postfix,
            '>',
            optional($.within),
          ),
        ),
      ),

    // A ket after `<s| …` closes an expectation value: it never starts a new statement.
    bra_expectation: ($) =>
      prec.dynamic(
        1,
        prec.right(
          seq(
            $.bra,
            field('observable', $._observable),
            // `|1>`, or `|prep()>` for a transition value to a preparation.
            choice($.ket, seq('|', field('ket', $._postfix), '>')),
            optional($.within),
          ),
        ),
      ),

    // `<0|+>`, `<bell()|00>`, `<00|bell()>`, `<φ|ψ>`: an amplitude.
    amplitude: ($) =>
      prec.dynamic(
        2,
        prec.right(
          seq(
            choice(
              $.bra_ket,
              seq(choice('<', $._line_start_angle), field('bra', $._postfix), $.ket),
              seq($.bra, field('ket', $.call_expression), '>'),
              seq(
                choice('<', $._line_start_angle),
                field('bra', $._postfix),
                '|',
                field('ket', $.call_expression),
                '>',
              ),
            ),
            optional($.within),
          ),
        ),
      ),

    within: ($) => seq('within', $._unary_like),

    // An observable has no `|` or comparison at its top level.
    _observable: ($) => choice($.observable_expression, $._unary_like),

    observable_expression: ($) => {
      const table = [
        [PREC.bitxor, '^'],
        [PREC.bitand, '&'],
        [PREC.shift, choice('<<', '>>')],
        [PREC.add, choice('+', '-')],
        [PREC.mul, choice('*', '/', '%')],
      ];
      return choice(
        ...table.map(([p, op]) =>
          prec.left(p, seq(field('left', $._observable), field('operator', op), field('right', $._observable))),
        ),
      );
    },

    if_expression: ($) =>
      prec.right(
        seq(
          'if',
          field('condition', $._expression),
          field('consequence', $.block),
          optional(seq('else', field('alternative', choice($.block, $.if_expression)))),
        ),
      ),

    while_expression: ($) => seq('while', field('condition', $._expression), field('body', $.block)),

    loop_expression: ($) => seq('loop', field('body', $.block)),

    for_expression: ($) =>
      seq(
        'for',
        field('variable', $.identifier),
        'in',
        field('start', $._expression),
        optional(seq(choice('..', '..='), field('end', $._expression))),
        field('body', $.block),
      ),

    sample_expression: ($) => seq('sample', field('shots', $._expression), field('body', $.block)),

    match_expression: ($) =>
      seq(
        'match',
        field('value', $._expression),
        '{',
        repeat(choice($.match_arm, ',')),
        '}',
      ),

    match_arm: ($) =>
      prec.right(
        seq(
          field('pattern', $._pattern),
          optional(seq('if', field('guard', $._expression))),
          '=>',
          field('value', $._expression),
        ),
      ),

    // Contextual keywords are preferred to the same word as a name when both parse.
    ctrl_expression: ($) =>
      prec.dynamic(
        1,
        seq('ctrl', $.ctrl_control, repeat(seq(',', $.ctrl_control)), field('body', $.block)),
      ),

    ctrl_control: ($) => seq(optional('!'), $._place),

    // A variable, field or element: what `ctrl` takes.
    _place: ($) => choice($.identifier, $.self, $.place_field, $.place_index),

    place_field: ($) =>
      prec(
        PREC.postfix,
        seq(
          field('value', $._place),
          '.',
          field('field', choice(alias($.identifier, $.field_identifier), $.integer)),
        ),
      ),

    place_index: ($) =>
      prec(PREC.postfix, seq(field('value', $._place), '[', field('index', $._expression), ']')),

    with_expression: ($) => prec.dynamic(1, seq('with', $.block, 'do', $.block)),

    unsafe_block: ($) => seq('unsafe', $.block),

    // Tokens

    identifier: (_) => /[A-Za-z_][A-Za-z0-9_]*/,

    self: (_) => 'self',

    boolean: (_) => choice('true', 'false'),

    integer: (_) => token(choice(/0x[0-9a-fA-F_]+/, /0b[01_]+/, /[0-9][0-9_]*/)),

    float: (_) => token(choice(/[0-9][0-9_]*\.[0-9][0-9_]*([eE][+-]?[0-9]+)?/, /[0-9][0-9_]*[eE][+-]?[0-9]+/)),

    // `2.0i`, `3i`: an imaginary literal, the number written directly against `i`.
    imaginary: (_) =>
      token(
        seq(
          choice(/[0-9][0-9_]*\.[0-9][0-9_]*([eE][+-]?[0-9]+)?/, /[0-9][0-9_]*([eE][+-]?[0-9]+)?/),
          'i',
        ),
      ),

    // Labels: `0 1 + -`, `(+i)`, `(-i)`, and computed ones `{expr}` (one level of braces).
    ket: (_) => token(seq('|', /([01+\-]|\([+\-]i\)|\{([^{}]|\{[^{}]*\})*\})+/, '>')),


    bra: (_) => token(seq('<', /([01+\-]|\([+\-]i\)|\{([^{}]|\{[^{}]*\})*\})+/, '|')),

    // `<0|+>`: fixed labels on both sides, one token, as a bra and a ket would be.
    bra_ket: (_) => token(seq('<', /([01+\-]|\([+\-]i\))+/, '|', /([01+\-]|\([+\-]i\))+/, '>')),

    string: ($) =>
      seq(
        '"',
        repeat(choice($.string_content, $.escape_sequence, alias('{{', $.escape_sequence), $.interpolation)),
        token.immediate('"'),
      ),

    string_content: (_) => token.immediate(prec(1, /[^"\\{]+/)),

    escape_sequence: (_) => token.immediate(seq('\\', choice(/[ntr0"\\]/, /u\{[0-9a-fA-F]+\}/))),

    interpolation: ($) =>
      seq(
        token.immediate('{'),
        $._expression,
        optional(seq(':', alias(token.immediate(/[^}]*/), $.format_spec))),
        '}',
      ),

    line_comment: (_) => token(seq('//', /[^\n]*/)),

    block_comment: (_) => token(seq('/*', /[^*]*\*+([^/*][^*]*\*+)*/, '/')),
  },
});
